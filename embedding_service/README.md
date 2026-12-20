# Embedding service

Step Functions submits `embedding_service process <video_key>` after summarization.
The worker gets the current sources and previously embedded text from the
ingestion state Lambda. It compares transcription text and summary discussion
independently, falling back to the title when the discussion field is absent.

Only missing vectors or exact text changes trigger OpenAI requests. An empty
or absent source leaves any existing vector untouched. Model changes alone
do not trigger regeneration. If nothing changed, the job exits before reading
the OpenAI secret. Otherwise it generates all needed vectors before sending
one save request. Generation or persistence failure fails the job.

## Configuration

- `INGESTION_STATE_FUNCTION_ARN` identifies the host Lambda.
- `OPENAI_SECRET_ARN` identifies the OpenAI API key in Secrets Manager.
- `OPENAI_MODEL` defaults to `text-embedding-3-small`.

## GT storage

The ingestion state Lambda resolves stream IDs, reads recording data from
DynamoDB and upserts supplied embeddings in a single PostgreSQL transaction.
It initializes the [pgvector schema](../ingestion_state/src/schema.sql)
on first database use in each execution environment. The existing table
stores 1,536-dimensional vectors. Other ingestion operations do not connect
to PostgreSQL.

Run `cargo test -p embedding_service` for local SDK tests. The
[transaction test](../ingestion_state/src/embeddings.rs) also requires Docker.
