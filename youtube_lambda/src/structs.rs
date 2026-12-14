use aws_sdk_dynamodb::Client as Dynamo;
use aws_sdk_lambda::Client as Lambda;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct Config {
    pub youtube_management_function: String,
    pub youtube_attempts_table: String,
}

#[derive(Clone)]
pub struct AppContext {
    pub management: String,
    pub attempts: String,
    pub db: Dynamo,
    pub lambda: Lambda,
}

impl gt_app::ContextProvider<Config> for AppContext {
    async fn new(config: Config, aws: aws_config::SdkConfig) -> Self {
        Self {
            management: config.youtube_management_function,
            attempts: config.youtube_attempts_table,
            db: Dynamo::new(&aws),
            lambda: Lambda::new(&aws),
        }
    }
}
