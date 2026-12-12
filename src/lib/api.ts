import { invoke } from '@tauri-apps/api/core';
import type { Clip, ClipResult, OpenVideoResponse, Settings } from './types';

export type { OpenVideoResponse };

export const api = {
  openVideo: (path: string) =>
    invoke<OpenVideoResponse>('open_video', { path }),

  saveClip: (currentPos: number, duration: number) =>
    invoke<ClipResult>('save_clip', { currentPos, duration }),

  getClips: () =>
    invoke<Clip[]>('get_clips'),

  deleteClip: (id: number) =>
    invoke<void>('delete_clip', { id }),

  startVideoServer: () =>
    invoke<string>('start_video_server'),

  getSettings: () =>
    invoke<Settings>('get_settings'),

  saveSettings: (settings: Settings) =>
    invoke<void>('save_settings', { settings }),
};
