# Thanks BrainlessSociety!
################################################################################
# Base stages
################################################################################
ARG RUST_VERSION
ARG DEBIAN_VERSION

# Use the official rust image as the base image for our rust build pipeline
FROM rust:${RUST_VERSION:-latest} AS rust_base

# Use the official debian image as the base image for our runtime image
FROM debian:${DEBIAN_VERSION:-latest} AS runtime_base

RUN apt-get update \
  && apt-get -y upgrade \
  && apt-get install -y --no-install-recommends \
  ca-certificates \
  && apt-get clean \
  && rm -rf /var/lib/apt/lists/*

FROM runtime_base AS runtime
# Create a non-root user to run the app
ARG USER=user
ARG UID=10001

WORKDIR /app

RUN useradd \
  --system \
  --uid "${UID}" \
  --shell "/sbin/nologin" \
  "${USER}"

# Install runtime dependencies
RUN apt-get update \
  && apt-get install -y --no-install-recommends \
  curl \
  ffmpeg \
  libssl-dev \
  pkg-config \
  python3 \
  python3-pip \
  && apt-get clean \
  && rm -rf /var/lib/apt/lists/*

################################################################################
# Chef stage
################################################################################
FROM rust_base AS rust_chef

# Install cargo-chef. Used to cache dependencies
RUN cargo install cargo-chef


################################################################################
# Planner stage
################################################################################
FROM rust_chef AS rust_planner

WORKDIR /app

COPY . .

RUN cargo chef prepare --recipe-path recipe.json


################################################################################
# Build stage
################################################################################
FROM rust_chef AS rust_builder

COPY --from=rust_planner /app/recipe.json recipe.json

# Build dependencies. This is the caching Docker layer
RUN cargo chef cook --release --recipe-path recipe.json

WORKDIR /app

COPY . .

# Run tests (If enabled)
ARG RUN_TESTS=false
RUN if [ "$RUN_TESTS" = "true" ]; then cargo test --release; fi

# Build all the subcrates
RUN cargo build --release

# Clean up build artifacts to save space
RUN rm -rf /app/target/release/build /app/target/release/deps/*.rlib /app/target/release/.fingerprint
RUN find /app/target/release -name "*.d" -delete

################################################################################
# Target stages for each binary
################################################################################

# ai_chat_lambda
FROM runtime_base AS ai_chat_lambda
COPY --from=rust_builder /app/target/release/ai_chat_lambda /bootstrap
ENTRYPOINT ["/bootstrap"]

# asset_processor
FROM runtime AS asset_processor
COPY --from=rust_builder /app/target/release/asset_processor /app/asset_processor
USER ${USER}
ENTRYPOINT ["/app/asset_processor"]

# audio_transcriber
FROM runtime AS audio_transcriber

RUN pip3 install --break-system-packages openai-whisper

RUN mkdir /model
RUN chown ${USER}:${USER} /model

USER ${USER}:${USER}

COPY --from=rust_builder --chown=${USER}:${USER} /app/audio_transcriber/download_model.py /app/download_model.py

RUN python3 /app/download_model.py

COPY --from=rust_builder --chown=${USER}:${USER} /app/target/release/audio_transcriber /app/audio_transcriber

ENTRYPOINT [ "/app/audio_transcriber" ]

# crud_api
FROM runtime_base AS crud_api
COPY --from=rust_builder /app/target/release/crud_api /bootstrap
ENTRYPOINT ["/bootstrap"]

# embedding_service
FROM runtime AS embedding_service
COPY --from=rust_builder --chown=${USER}:${USER} /app/target/release/embedding_service /app/embedding_service
ENTRYPOINT [ "/app/embedding_service" ]

# chat_processor_lambda
FROM runtime_base AS chat_processor_lambda
COPY --from=rust_builder /app/target/release/chat_processor_lambda /bootstrap
ENTRYPOINT ["/bootstrap"]

# media_lambda
FROM public.ecr.aws/lambda/python:3 AS media_lambda
COPY media_lambda/main.py ${LAMBDA_TASK_ROOT}
CMD [ "main.handler" ]

# render_job
FROM runtime AS render_job

COPY --from=rust_builder --chown=${USER}:${USER} /app/target/release/render_job /app/render_job
ENTRYPOINT [ "/app/render_job" ]

# render_job_new
FROM runtime AS render_job_new

COPY --from=rust_builder --chown=${USER}:${USER} /app/target/release/render_job_new /app/render_job_new
ENTRYPOINT [ "/app/render_job_new" ]

# pipeline
FROM runtime_base AS pipeline
COPY --from=rust_builder /app/target/release/pipeline /bootstrap
ENTRYPOINT ["/bootstrap"]

# render_job_status_handler
FROM runtime_base AS render_job_status_handler
COPY --from=rust_builder /app/target/release/render_job_status_handler /bootstrap
ENTRYPOINT ["/bootstrap"]

# render_pipeline_start
FROM runtime_base AS render_pipeline_start
COPY --from=rust_builder /app/target/release/render_pipeline_start /bootstrap
ENTRYPOINT ["/bootstrap"]

# render_pipeline_reporter
FROM runtime_base AS render_pipeline_reporter
COPY --from=rust_builder /app/target/release/render_pipeline_reporter /bootstrap
ENTRYPOINT ["/bootstrap"]

# ingestion_state
FROM runtime_base AS ingestion_state
COPY --from=rust_builder /app/target/release/ingestion_state /bootstrap
ENTRYPOINT ["/bootstrap"]

# generate_stream_playlist
FROM runtime_base AS generate_stream_playlist
COPY --from=rust_builder /app/target/release/generate_stream_playlist /bootstrap
ENTRYPOINT ["/bootstrap"]

# summarize_transcription
FROM runtime_base AS summarize_transcription
COPY --from=rust_builder /app/target/release/summarize_transcription /bootstrap
ENTRYPOINT ["/bootstrap"]

# twitch_lambda
FROM runtime_base AS twitch_lambda
COPY --from=rust_builder /app/target/release/twitch_lambda /bootstrap
ENTRYPOINT ["/bootstrap"]

# upload_video
FROM runtime_base AS upload_video
COPY --from=rust_builder /app/target/release/upload_video /bootstrap
ENTRYPOINT ["/bootstrap"]

# video_ingestor
FROM runtime AS video_ingestor

COPY --from=rust_builder --chown=${USER}:${USER} /app/target/release/video_ingestor /app/video_ingestor
ENTRYPOINT [ "/app/video_ingestor" ]

# youtube_lambda
FROM runtime_base AS youtube_lambda
COPY --from=rust_builder /app/target/release/youtube_lambda /bootstrap
ENTRYPOINT ["/bootstrap"]

# youtube_upload_pipeline_start
FROM runtime_base AS youtube_upload_pipeline_start
COPY --from=rust_builder /app/target/release/youtube_upload_pipeline_start /bootstrap
ENTRYPOINT ["/bootstrap"]

# youtube_upload_pipeline_reporter
FROM runtime_base AS youtube_upload_pipeline_reporter
COPY --from=rust_builder /app/target/release/youtube_upload_pipeline_reporter /bootstrap
ENTRYPOINT ["/bootstrap"]

# youtube_uploader_lambda
FROM public.ecr.aws/lambda/python:3 AS youtube_uploader_lambda
COPY youtube_uploader_lambda/main.py ${LAMBDA_TASK_ROOT}
CMD [ "main.handler" ]

# websocket_lambda
FROM public.ecr.aws/lambda/python:3.13 AS websocket_lambda
COPY websocket_lambda/Pipfile websocket_lambda/Pipfile.lock ${LAMBDA_TASK_ROOT}
RUN pip install --no-cache-dir pipenv && \
  pipenv install --system --deploy
COPY websocket_lambda/*.py ${LAMBDA_TASK_ROOT}/
# Default handler can be overridden at runtime
CMD [ "connect.handler" ]

# widget_updater_lambda
FROM runtime_base AS widget_updater_lambda
COPY --from=rust_builder /app/target/release/widget_updater_lambda /bootstrap
ENTRYPOINT ["/bootstrap"]

# ingestion_management_lambda
FROM runtime_base AS ingestion_management_lambda
COPY --from=rust_builder /app/target/release/ingestion_management_lambda /bootstrap
ENTRYPOINT ["/bootstrap"]

# youtube_connections
FROM runtime_base AS youtube_connections
COPY --from=rust_builder /app/target/release/youtube_connections /bootstrap
ENTRYPOINT ["/bootstrap"]
