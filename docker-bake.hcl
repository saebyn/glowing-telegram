# Build all images with `docker buildx bake all`
# Build a specific image with `docker buildx bake ai_chat_lambda`
# Build in batches: `docker buildx bake batch1`, `docker buildx bake batch2`
group "all" {
  targets = [
    "ai_chat_lambda",
    "asset_processor",
    "audio_transcriber",
    "chat_processor_lambda",
    "crud_api",
    "embedding_service",
    "ingestion_management_lambda",
    "ingestion_state",
    "media_lambda",
    "render_job",
    "render_job_new",
    "pipeline",
    "render_job_status_handler",
    "render_pipeline_start",
    "render_pipeline_reporter",
    "generate_stream_playlist",
    "summarize_transcription",
    "twitch_lambda",
    "upload_video",
    "video_ingestor",
    "websocket_lambda",
    "widget_updater_lambda",
    "youtube_connections",
    "youtube_upload_pipeline_start",
    "youtube_upload_pipeline_reporter",
    "youtube_lambda",
    "youtube_uploader_lambda",
  ]
}

# First batch - smaller images
group "batch1" {
  targets = [
    "ai_chat_lambda",
    "chat_processor_lambda",
    "crud_api", 
    "embedding_service",
    "ingestion_management_lambda",
    "ingestion_state",
    "pipeline",
    "render_job_status_handler",
    "render_pipeline_start",
    "render_pipeline_reporter",
    "generate_stream_playlist",
    "summarize_transcription",
    "twitch_lambda",
    "upload_video",
    "websocket_lambda",
    "widget_updater_lambda",
    "youtube_connections",
    "youtube_upload_pipeline_start",
    "youtube_upload_pipeline_reporter",
    "youtube_lambda",
    "youtube_uploader_lambda",
  ]
}

# Second batch - larger images with special requirements  
group "batch2" {
  targets = [
    "asset_processor",
    "audio_transcriber",
    "media_lambda",
    "render_job",
    "render_job_new",
    "video_ingestor",
  ]
}

target "ai_chat_lambda" {
  dockerfile = "Dockerfile"
  context = "."
  target = "ai_chat_lambda"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/ai-chat-lambda:latest"]
}

target "asset_processor" {
  dockerfile = "Dockerfile"
  context = "."
  target = "asset_processor"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/asset-processor:latest"]
}

target "audio_transcriber" {
  dockerfile = "Dockerfile"
  context = "."
  target = "audio_transcriber"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/audio-transcription:latest"]
}

target "chat_processor_lambda" {
  dockerfile = "Dockerfile"
  context = "."
  target = "chat_processor_lambda"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/chat-processor-lambda:latest"]
}

target "crud_api" {
  dockerfile = "Dockerfile"
  context = "."
  target = "crud_api"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/crud-lambda:latest"]
}

target "embedding_service" {
  dockerfile = "Dockerfile"
  context = "."
  target = "embedding_service"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/embedding-service:latest"]
}

target "ingestion_management_lambda" {
  dockerfile = "Dockerfile"
  context = "."
  target = "ingestion_management_lambda"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/ingestion-management-lambda:latest"]
}

target "ingestion_state" {
  dockerfile = "Dockerfile"
  context = "."
  target = "ingestion_state"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/ingestion-state-lambda:latest"]
}

target "media_lambda" {
  dockerfile = "Dockerfile"
  context = "."
  target = "media_lambda"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/media-lambda:latest"]
}

target "render_job" {
  dockerfile = "Dockerfile"
  context = "."
  target = "render_job"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/render-job:latest"]
}

target "render_job_new" {
  dockerfile = "Dockerfile"
  context = "."
  target = "render_job_new"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/render-job-new:latest"]
}

target "pipeline" {
  dockerfile = "Dockerfile"
  context = "."
  target = "pipeline"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/pipeline:latest"]
}

target "render_job_status_handler" {
  dockerfile = "Dockerfile"
  context = "."
  target = "render_job_status_handler"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/render-job-status-handler:latest"]
}

target "render_pipeline_start" {
  dockerfile = "Dockerfile"
  context = "."
  target = "render_pipeline_start"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/render-pipeline-start:latest"]
}

target "render_pipeline_reporter" {
  dockerfile = "Dockerfile"
  context = "."
  target = "render_pipeline_reporter"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/render-pipeline-reporter:latest"]
}

target "generate_stream_playlist" {
  dockerfile = "Dockerfile"
  context = "."
  target = "generate_stream_playlist"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/generate-stream-playlist-lambda:latest"]
}

target "summarize_transcription" {
  dockerfile = "Dockerfile"
  context = "."
  target = "summarize_transcription"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/summarize-transcription-lambda:latest"]
}

target "twitch_lambda" {
  dockerfile = "Dockerfile"
  context = "."
  target = "twitch_lambda"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/twitch-lambda:latest"]
}

target "upload_video" {
  dockerfile = "Dockerfile"
  context = "."
  target = "upload_video"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/upload-video:latest"]
}

target "video_ingestor" {
  dockerfile = "Dockerfile"
  context = "."
  target = "video_ingestor"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/video-ingestor:latest"]
}

target "youtube_lambda" {
  dockerfile = "Dockerfile"
  context = "."
  target = "youtube_lambda"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/youtube-lambda:latest"]
}

target "websocket_lambda" {
  dockerfile = "Dockerfile"
  context = "."
  target = "websocket_lambda"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/websocket-lambda:latest"]
}

target "widget_updater_lambda" {
  dockerfile = "Dockerfile"
  context = "."
  target = "widget_updater_lambda"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/widget-updater-lambda:latest"]
}

target "youtube_uploader_lambda" {
  dockerfile = "Dockerfile"
  context = "."
  target = "youtube_uploader_lambda"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/youtube-uploader-lambda:latest"]
}

target "youtube_connections" {
  dockerfile = "Dockerfile"
  context = "."
  target = "youtube_connections"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/youtube-connections:latest"]
}

target "youtube_upload_pipeline_start" {
  dockerfile = "Dockerfile"
  context = "."
  target = "youtube_upload_pipeline_start"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/youtube-upload-pipeline-start:latest"]
}

target "youtube_upload_pipeline_reporter" {
  dockerfile = "Dockerfile"
  context = "."
  target = "youtube_upload_pipeline_reporter"
  tags = ["159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/youtube-upload-pipeline-reporter:latest"]
}
