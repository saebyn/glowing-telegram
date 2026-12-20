# Embedding tests

Run `./embedding_service/tests/run_integration_tests.sh` from the workspace root.
The worker tests use local Lambda, Secrets Manager and OpenAI responses.
The state adapter test starts a disposable pgvector container and verifies
selective updates and rollback on an invalid second vector.
