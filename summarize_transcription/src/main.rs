/**
 * This is the main entrypoint for the `summarize_transcription` lambda function.
 *
 * The function summarizes an audio transcription using the `OpenAI` API and
 * persists the result through the host's ingestion state Lambda.
 */
use gt_ingestion_state::SummarizationOutput;
use lambda_runtime::{Diagnostic, Error, LambdaEvent, service_fn};
use openai_dive::v1::error::APIError;
use openai_dive::v1::resources::shared::FinishReason::StopSequenceReached;
use openai_dive::v1::resources::shared::ReasoningEffort;
use openai_dive::v1::{
    api::Client,
    resources::chat::{
        ChatCompletionParametersBuilder, ChatCompletionResponseFormat,
        ChatMessage, ChatMessageContent, JsonSchema,
    },
};
use serde::{Deserialize, Serialize};

const RESPONSE_JSON_SCHEMA: &str = include_str!("response_json_schema.json");

#[derive(Debug, Deserialize)]
struct Config {
    openai_secret_arn: String,
    ingestion_state_function_arn: String,
    openai_model: String,
    openai_instructions: String,
}

#[derive(Deserialize, Debug)]
struct Request {
    summarization_instructions: Option<String>,
    input_key: String,
    transcription_context: String,
    summarization_context: String,
}

#[derive(Debug, Serialize)]
struct Response {
    transcription_context: String,
    summarization_context: String,
}

#[derive(Debug)]
struct ErrorResponse {
    error_type: String,
    error_message: String,
}

impl ErrorResponse {
    fn new(error_type: &str, error_message: &str) -> Self {
        Self {
            error_type: error_type.to_owned(),
            error_message: error_message.to_owned(),
        }
    }
}

impl From<gt_ingestion_state::Error> for ErrorResponse {
    fn from(error: gt_ingestion_state::Error) -> Self {
        tracing::error!(?error, "Ingestion state request failed");
        match error {
            gt_ingestion_state::Error::Function {
                diagnostic: Some(diagnostic),
                ..
            } => Self {
                error_type: diagnostic.error_type,
                error_message: diagnostic.error_message,
            },
            _ => Self::new("ServerError", "Ingestion state request failed"),
        }
    }
}

impl From<ErrorResponse> for Diagnostic {
    fn from(error: ErrorResponse) -> Self {
        Self {
            error_type: error.error_type,
            error_message: error.error_message,
        }
    }
}

#[derive(Debug)]
struct AppContext {
    ingestion_state: gt_ingestion_state::Client,
    secrets_manager: aws_sdk_secretsmanager::Client,
    config: Config,
}

impl gt_app::ContextProvider<Config> for AppContext {
    async fn new(config: Config, aws_config: aws_config::SdkConfig) -> Self {
        let ingestion_state = gt_ingestion_state::Client::new(
            aws_sdk_lambda::Client::new(&aws_config),
            config.ingestion_state_function_arn.clone(),
        );
        let secrets_manager = aws_sdk_secretsmanager::Client::new(&aws_config);

        Self {
            ingestion_state,
            secrets_manager,
            config,
        }
    }
}

#[derive(Debug, Serialize)]
struct SummarizationInput {
    transcription: Vec<PromptSegment>,
    summarization_context: String,
}

// Keep Whisper diagnostics and token IDs out of the OpenAI prompt.
#[derive(Debug, Serialize)]
struct PromptSegment {
    start: f64,
    end: f64,
    text: String,
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let app_context = &gt_app::create_app_context().await.unwrap();

    lambda_runtime::run(service_fn(
        move |event: LambdaEvent<Request>| async move {
            handler(app_context, event).await
        },
    ))
    .await?;
    Ok(())
}

async fn handler(
    app_context: &AppContext,
    event: LambdaEvent<Request>,
) -> Result<Response, ErrorResponse> {
    summarize(app_context, event.payload, Client::new).await
}

async fn summarize(
    app_context: &AppContext,
    payload: Request,
    create_openai_client: impl FnOnce(String) -> Client + Send,
) -> Result<Response, ErrorResponse> {
    let config = &app_context.config;

    let transcription = app_context
        .ingestion_state
        .get_transcription(&payload.input_key)
        .await?;

    let transcription = transcription
        .segments
        .into_iter()
        .map(|segment| PromptSegment {
            start: segment.start,
            end: segment.end,
            text: segment.text,
        })
        .collect();

    // Get the openai api key from secrets manager
    let openai_secret = fetch_openai_secret(app_context).await?;

    // Call the openai api with the transcription result and summarization_context
    let openai_client = create_openai_client(openai_secret);

    // Parse the JSON schema from the embedded file
    let json_schema: JsonSchema = serde_json::from_str(RESPONSE_JSON_SCHEMA)
        .map_err(|_| {
        ErrorResponse::new(
            "InvalidResponseSchema",
            "Invalid response schema from OpenAI",
        )
    })?;

    let parameters = ChatCompletionParametersBuilder::default()
        .model(config.openai_model.clone())
        // Preserve the non-reasoning behavior of the previous GPT-4o model.
        .reasoning_effort(ReasoningEffort::None)
        .response_format(ChatCompletionResponseFormat::JsonSchema {
            json_schema,
        })
        .messages(vec![
            ChatMessage::System {
                name: None,
                content: ChatMessageContent::Text(
                    payload.summarization_instructions.unwrap_or_else(|| config.openai_instructions.clone()),
                ),
            },
            ChatMessage::User {
                name: None,
                content: ChatMessageContent::Text(
                    serde_json::to_string(&SummarizationInput {
                        transcription,
                        summarization_context: payload.summarization_context,
                    })
                    .map_err(|_| {
                        ErrorResponse::new(
                            "InvalidInput",
                            "Invalid input for summarization task",
                        )
                    })?,
                ),
            },
        ])
        .build()
        .map_err(|_| ErrorResponse::new(
            "InvalidInput",
            "Invalid input for summarization task parameters: cannot build parameters",
        ))?;

    let response = match openai_client.chat().create(parameters).await {
        Ok(response) => response,
        Err(APIError::RateLimitError(message)) => {
            tracing::warn!("Rate limit reached: {}", message);
            return Err(ErrorResponse::new(
                "RateLimitError",
                "Rate limit reached",
            ));
        }
        Err(err) => {
            tracing::error!("Failed to complete chat: {:?}", err);
            return Err(ErrorResponse::new(
                "ServerError",
                "Failed to call OpenAI API",
            ));
        }
    };

    // Check that we got a choice from the openai api
    let choice = response.choices.into_iter().next().ok_or_else(|| {
        ErrorResponse::new("InvalidResponse", "Invalid response from OpenAI")
    })?;

    // Check that the finish_reason is StopSequenceReached
    assert_eq!(choice.finish_reason.unwrap(), StopSequenceReached);

    // get the assistant's response
    let ChatMessage::Assistant {
        content: Some(ChatMessageContent::Text(text)),
        ..
    } = choice.message
    else {
        return Err(ErrorResponse::new(
            "InvalidResponse",
            "Invalid response from OpenAI",
        ));
    };

    // Parse the result as a SummarizationOutput
    let result =
        serde_json::from_str::<SummarizationOutput>(&text).map_err(|_| {
            ErrorResponse::new(
                "InvalidResponse",
                "Invalid response from OpenAI",
            )
        })?;

    let summarization_context = result.summary_context.clone();

    app_context
        .ingestion_state
        .save_summary(&payload.input_key, &result)
        .await?;

    Ok(Response {
        summarization_context,
        transcription_context: payload.transcription_context,
    })
}

async fn fetch_openai_secret(
    shared_resources: &AppContext,
) -> Result<String, ErrorResponse> {
    let openai_secret = shared_resources
        .secrets_manager
        .get_secret_value()
        .secret_id(&shared_resources.config.openai_secret_arn)
        .send()
        .await
        .map_err(|_| ErrorResponse::new("SecretNotFound", "Secret not found"))?
        .secret_string
        .ok_or_else(|| {
            ErrorResponse::new("SecretNotFound", "Secret not found")
        })?;
    Ok(openai_secret)
}

#[cfg(test)]
mod tests;
