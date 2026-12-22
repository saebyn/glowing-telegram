// Compiled against the packed package, without importing CDK at runtime.
import type {
  IngestionStateRequest, IngestionStateResponse, Transcription,
  EmbeddingInput, VideoIngestionResults,
} from '@saebyn/glowing-telegram-cdk-constructs/ingestion-state';

type Operation = IngestionStateRequest['operation'];
type Replies = IngestionStateResponse['operation'];
const sameOperations: [Operation, Replies] extends [Replies, Operation] ? true : never = true;

function read(request: IngestionStateRequest, transcription: Transcription): IngestionStateResponse {
  if (request.operation === 'get_transcription') {
    const id: string = request.recording_id;
    // @ts-expect-error Only the save operation carries a transcription.
    request.transcription;
    return { operation: request.operation, transcription };
  }
  throw new Error('Unsupported operation');
}

const requests: IngestionStateRequest[] = [
  { operation: 'set_recording_count', stream_id: 's', count: 2 },
  { operation: 'save_video_ingestion_results', recording_id: 'r', results: {
    metadata: { version: 'v1', value: { probe: { streams: [{ width: 1920 }] }, video_frame_count: 60 } },
    silence: { version: 'v2', value: [{ start: { secs: 0, nanos: 1 }, end: { secs: 1, nanos: 0 } }] },
  } },
  { operation: 'save_embeddings', recording_id: 'r', results: {
    summary: { content: 'text', vector: [0.5] },
  } },
  // @ts-expect-error The request must contain the complete summary.
  { operation: 'save_summary', recording_id: 'r' },
];

const input: EmbeddingInput = {
  transcription_text: 'text',
  existing: { summary: null, transcription: null },
  summary: { title: 'Title', summary_main_discussion: null },
};
const responses: IngestionStateResponse[] = [
  { operation: 'save_summary' },
  { operation: 'get_embedding_input', input },
  { operation: 'get_transcription_metadata', metadata: { silence: [], duration: null } },
  // @ts-expect-error A nullable field is still present in the JSON response.
  { operation: 'get_transcription_metadata', metadata: { silence: [] } },
];

// @ts-expect-error A skipped update is omitted rather than serialized as null.
const invalid: VideoIngestionResults = { audio: null };
