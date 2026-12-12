export interface OpenVideoResponse {
  play_path: string;
  source_path: string;
  stream_url: string;
  duration: number;
  converted: boolean;
}

export interface ClipResult {
  success: boolean;
  path: string;
  start_time: number;
  end_time: number;
  error: string | null;
}

export interface Clip {
  id: number;
  video_path: string;
  clip_path: string;
  start_time: number;
  end_time: number;
  created_at: string;
}

export type Theme = 'dark' | 'light';

export interface Settings {
  buffer_before: number;
  buffer_after: number;
  clip_key: string;
  output_dir: string | null;
  theme: Theme;
}
