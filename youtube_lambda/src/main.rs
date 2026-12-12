use axum::{
    Router,
    routing::{get, post},
};

mod handlers;
mod structs;
mod youtube;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let context: structs::AppContext = gt_app::create_app_context().await?;
    let app = Router::new()
        .route("/auth/youtube/url", post(handlers::authorize))
        .route("/auth/youtube/callback", post(handlers::callback))
        .route("/auth/youtube/connection", get(handlers::status))
        .with_state(context);
    gt_axum::run_lambda_app(app).await
}
