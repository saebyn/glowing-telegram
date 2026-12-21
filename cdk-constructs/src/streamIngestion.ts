/** One source in playback order. Keys are relative to the configured buckets. */
export interface IngestionRecording {
  /** Stable host identifier used by the ingestion state adapter. */
  recording_id: string;
  input_key: string;
  /** Base key under the audio, keyframes, peaks and transcode prefixes. */
  output_key: string;
}

export interface IngestionContext {
  transcription?: string;
  summarization?: string;
}

/** Direct input to the processing state machine, after host discovery. */
export interface StreamIngestionInput {
  stream_id: string;
  /** Nonempty. Recording IDs and output keys must each be unique. */
  recordings: IngestionRecording[];
  /** Zero-based FFmpeg audio index shared by all recordings. */
  speech_track_number: number;
  initial_context?: IngestionContext;
}
