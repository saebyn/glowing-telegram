CREATE EXTENSION IF NOT EXISTS vector;
CREATE TABLE IF NOT EXISTS embeddings (
    id TEXT PRIMARY KEY,
    stream_id TEXT NOT NULL,
    video_key TEXT NOT NULL,
    content TEXT NOT NULL,
    content_type TEXT NOT NULL,
    embedding vector(1536),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    metadata JSONB DEFAULT '{}'::jsonb
);
CREATE INDEX IF NOT EXISTS idx_embeddings_stream_id ON embeddings (stream_id);
CREATE INDEX IF NOT EXISTS idx_embeddings_video_key ON embeddings (video_key);
CREATE INDEX IF NOT EXISTS idx_embeddings_content_type ON embeddings (content_type);
CREATE INDEX IF NOT EXISTS idx_embeddings_embedding_hnsw ON embeddings USING hnsw (embedding vector_cosine_ops);
