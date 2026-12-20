#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
cargo test -p embedding_service
cargo test -p ingestion_state embeddings::tests -- --include-ignored
