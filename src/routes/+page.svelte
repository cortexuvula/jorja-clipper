<script lang="ts">
  import { onMount } from 'svelte';
  import { api } from '$lib/api';
  import { open, confirm } from '@tauri-apps/plugin-dialog';
  import { stat } from '@tauri-apps/plugin-fs';
  import VideoPlayer from '$lib/components/VideoPlayer.svelte';
  import SettingsDialog from '$lib/components/SettingsDialog.svelte';
  import type { Settings, Clip } from '$lib/types';

  const WEB_COMPATIBLE_EXTENSIONS = new Set(['mp4', 'webm', 'ogg', 'ogv', 'm4v']);

  function isWebCompatibleFormat(filePath: string): boolean {
    const ext = filePath.split('.').pop()?.toLowerCase() ?? '';
    return WEB_COMPATIBLE_EXTENSIONS.has(ext);
  }

  let videoPath = $state('');
  let streamUrl = $state('');
  let loadId = $state(0);
  let probedDuration = $state(0);
  let duration = $state(0);
  let position = $state(0);
  let clips: Clip[] = $state([]);

  // In-flight operation guards
  let isOpening = $state(false);
  let isClipping = $state(false);
  let deletingIds = $state<Set<number>>(new Set());
  let clipsRequestId = 0;

  // Toast notification state
  let toastMessage = $state('');
  let toastType = $state<'success' | 'error'>('success');
  let toastTimeout: ReturnType<typeof setTimeout> | null = null;

  function showToast(message: string, type: 'success' | 'error' = 'success') {
    toastMessage = message;
    toastType = type;
    if (toastTimeout) clearTimeout(toastTimeout);
    toastTimeout = setTimeout(() => { toastMessage = ''; }, 3000);
  }

  let settingsOpen = $state(false);
  let settingsSaveError = $state<string | null>(null);
  let savedSettings: Settings = $state({
    buffer_before: 5.0,
    buffer_after: 5.0,
    clip_key: 'c',
    output_dir: null,
    theme: 'dark'
  });
  let settings: Settings = $state({
    buffer_before: 5.0,
    buffer_after: 5.0,
    clip_key: 'c',
    output_dir: null,
    theme: 'dark'
  });

  function openSettings() {
    if (settingsOpen || isOpening || isClipping) return;
    savedSettings = $state.snapshot(settings);
    settingsSaveError = null;
    settingsOpen = true;
  }

  async function saveSettings(newSettings: Settings) {
    settingsSaveError = null;
    try {
      const normalized: Settings = {
        ...$state.snapshot(newSettings),
        output_dir: newSettings.output_dir?.trim() ? newSettings.output_dir.trim() : null,
      };
      await api.saveSettings(normalized);
      settings = normalized;
      savedSettings = $state.snapshot(normalized);
      showToast('Settings saved', 'success');
    } catch (e) {
      const message = e instanceof Error ? e.message : String(e);
      settingsSaveError = message;
      showToast('Failed to save settings: ' + message, 'error');
      throw e; // Re-throw so SettingsDialog keeps the dialog open
    }
  }

  async function refreshClips() {
    const requestId = ++clipsRequestId;
    try {
      const loaded = await api.getClips();
      if (requestId === clipsRequestId) {
        clips = loaded;
      }
    } catch (e) {
      if (requestId === clipsRequestId) {
        console.error('Failed to load clips:', e);
      }
    }
  }

  async function openVideo() {
    if (settingsOpen || isOpening || isClipping) return;
    isOpening = true;
    try {
      const selected = await open({
        multiple: false,
        filters: [{
          name: 'Video',
          extensions: ['mp4', 'mkv', 'avi', 'mov', 'webm', 'ts', 'ogg', 'ogv', 'm4v']
        }]
      });

      if (typeof selected === 'string') {
        // Warn for large non-web files that require FFmpeg conversion
        if (!isWebCompatibleFormat(selected)) {
          const fileStat = await stat(selected);
          const fileSizeGB = fileStat.size / (1024 * 1024 * 1024);

          if (fileSizeGB > 10) {
            const proceed = await confirm(
              `This file is ${fileSizeGB.toFixed(1)}GB. Conversion may take a long time and require significant disk space. Continue?`,
              { title: 'Large File Warning', kind: 'warning' }
            );
            if (!proceed) return;
          }
        }

        const response = await api.openVideo(selected);
        position = 0;
        probedDuration = response.duration;
        duration = response.duration;
        videoPath = response.play_path;
        streamUrl = response.stream_url;
        loadId += 1;
        clipsRequestId += 1;
        clips = [];
        await refreshClips();
      }
    } catch (e) {
      showToast('Failed to open video: ' + (e instanceof Error ? e.message : String(e)), 'error');
    } finally {
      isOpening = false;
    }
  }

  function onPositionChange(newPosition: number, newDuration: number) {
    position = newPosition;
    if (Number.isFinite(newDuration) && newDuration > 0) {
      duration = newDuration;
    }
  }

  async function saveClip() {
    if (settingsOpen || !videoPath || isOpening || isClipping) return;
    isClipping = true;
    try {
      const result = await api.saveClip(position, duration);
      if (result.success) {
        const filename = result.path.split(/[\\/]/).pop() ?? result.path;
        showToast('Clip saved: ' + filename, 'success');
        await refreshClips();
      } else {
        showToast('Clip failed: ' + (result.error ?? 'unknown error'), 'error');
      }
    } catch (e) {
      showToast('Clip error: ' + (e instanceof Error ? e.message : String(e)), 'error');
    } finally {
      isClipping = false;
    }
  }

  async function deleteClip(clip: Clip) {
    if (settingsOpen || deletingIds.has(clip.id)) return;
    deletingIds = new Set([...deletingIds, clip.id]);
    try {
      await api.deleteClip(clip.id);
      const filename = clip.clip_path.split(/[\\/]/).pop() ?? clip.clip_path;
      showToast('Deleted: ' + filename, 'success');
      await refreshClips();
    } catch (e) {
      showToast('Delete failed: ' + (e instanceof Error ? e.message : String(e)), 'error');
    } finally {
      const next = new Set(deletingIds);
      next.delete(clip.id);
      deletingIds = next;
    }
  }

  // Clips refresh interval
  let clipsRefreshInterval: ReturnType<typeof setInterval> | null = null;

  onMount(() => {
    // Load saved settings from backend
    api.getSettings()
      .then(loadedSettings => {
        settings = {
          ...loadedSettings,
          output_dir: loadedSettings.output_dir ?? null,
        };
        savedSettings = $state.snapshot(settings);
      })
      .catch((e) => {
        console.error('Failed to load settings:', e);
      });

    // Register global shortcuts
    const handleKeydown = async (e: KeyboardEvent) => {
      if (settingsOpen || isOpening || isClipping) return;
      if (e.ctrlKey || e.metaKey || e.altKey) return;
      if (e.repeat) return;

      const target = e.target;
      if (
        target instanceof HTMLElement &&
        (target instanceof HTMLInputElement ||
          target instanceof HTMLTextAreaElement ||
          target instanceof HTMLSelectElement ||
          target.isContentEditable ||
          target.closest('[contenteditable="true"], [contenteditable=""]'))
      ) {
        return; // Don't intercept when typing
      }

      if (e.key === 'o' || e.key === 'O') {
        e.preventDefault();
        await openVideo();
      } else if (
        settings.clip_key &&
        e.key.toLowerCase() === settings.clip_key.toLowerCase()
      ) {
        e.preventDefault();
        await saveClip();
      }
    };

    window.addEventListener('keydown', handleKeydown);

    // Refresh clips list every 3 seconds to detect manual deletions
    // Skip refresh when app is not visible or opening a video
    clipsRefreshInterval = setInterval(async () => {
      if (videoPath && !isOpening && !document.hidden) {
        await refreshClips();
      }
    }, 3000);

    return () => {
      window.removeEventListener('keydown', handleKeydown);
      if (clipsRefreshInterval) clearInterval(clipsRefreshInterval);
      if (toastTimeout) clearTimeout(toastTimeout);
    };
  });
</script>

<div class="main-layout" data-theme={settings.theme}>
  <div class="video-section" inert={settingsOpen}>
    <div class="video-wrapper">
      <VideoPlayer
        {videoPath}
        {streamUrl}
        {loadId}
        {isOpening}
        {probedDuration}
        {onPositionChange}
        {settingsOpen}
      />
    </div>

    <div class="controls">
      <button type="button" onclick={openVideo} disabled={isOpening || isClipping}>
        {isOpening ? 'Opening...' : 'Open (O)'}
      </button>
      <button type="button" onclick={saveClip} disabled={!videoPath || isOpening || isClipping}>
        {isClipping ? 'Clipping...' : `Clip (${settings.clip_key.toUpperCase()})`}
      </button>
      <button type="button" onclick={openSettings} disabled={isOpening || isClipping}>
        Settings
      </button>
    </div>

    {#if videoPath}
      <div class="status">
        Position: {position.toFixed(1)}s / {duration.toFixed(1)}s
      </div>
    {/if}
  </div>

  <div class="clips-section" inert={settingsOpen}>
    <h2>Saved Clips ({clips.length})</h2>
    {#if clips.length === 0}
      <p class="placeholder">
        {videoPath ? `No clips yet — press ${settings.clip_key.toUpperCase()} to save one` : 'Open a video to see clips'}
      </p>
    {:else}
      <ul class="clip-list">
        {#each clips as clip (clip.id)}
          {@const clipName = clip.clip_path.split(/[\\/]/).pop() ?? clip.clip_path}
          <li class="clip-item">
            <div class="clip-info">
              <div class="clip-name">{clipName}</div>
              <div class="clip-time">
                {clip.start_time.toFixed(1)}s — {clip.end_time.toFixed(1)}s
              </div>
            </div>
            <button
              type="button"
              class="delete-btn"
              onclick={() => deleteClip(clip)}
              disabled={deletingIds.has(clip.id)}
              title="Delete clip"
              aria-label={`Delete clip ${clipName}`}
            >×</button>
          </li>
        {/each}
      </ul>
    {/if}
  </div>

  {#if toastMessage}
    <div
      class="toast"
      class:toast-success={toastType === 'success'}
      class:toast-error={toastType === 'error'}
      role="status"
      aria-live="polite"
    >
      {toastMessage}
    </div>
  {/if}

  <SettingsDialog
    bind:open={settingsOpen}
    bind:settings={settings}
    bind:saveError={settingsSaveError}
    onsave={saveSettings}
    oncancel={() => {
      settings = $state.snapshot(savedSettings);
      settingsSaveError = null;
      settingsOpen = false;
    }}
  />
</div>

<style>
  :global(body) {
    margin: 0;
    padding: 0;
    overflow: hidden;
    height: 100vh;
  }

  :global(#app-root) {
    display: contents;
  }

  /* Dark theme (default) */
  .main-layout[data-theme="dark"], .main-layout:not([data-theme]) {
    --bg-primary: #1a1a2e;
    --bg-secondary: #16213e;
    --bg-tertiary: #0f3460;
    --text-primary: #e0e0e0;
    --text-secondary: #888;
    --accent: #e94560;
    --border: #0f3460;
    --danger: #9b2226;
    --danger-text: #fec89a;
    color-scheme: dark;
  }

  /* Light theme */
  .main-layout[data-theme="light"] {
    --bg-primary: #f5f5f5;
    --bg-secondary: #e8e8e8;
    --bg-tertiary: #d0d0d0;
    --text-primary: #1a1a1a;
    --text-secondary: #666;
    --accent: #d63447;
    --border: #c0c0c0;
    --danger: #ae2012;
    --danger-text: #fec89a;
    color-scheme: light;
  }

  .main-layout {
    display: grid;
    grid-template-columns: minmax(0, 2fr) minmax(14rem, 1fr);
    grid-template-rows: minmax(18rem, 1fr);
    height: 100vh;
    height: 100dvh;
    gap: clamp(0.5rem, 2vw, 1rem);
    padding: clamp(0.5rem, 2vw, 1rem);
    color: var(--text-primary);
    overflow: auto;
    box-sizing: border-box;
    transition: background 0.3s ease;
    background: var(--bg-primary);
  }

  .video-section {
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
    min-width: 0;
    min-height: 0;
    overflow: hidden;
  }

  .video-wrapper {
    flex: 1;
    min-height: 0;
    overflow: hidden;
  }

  .controls {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem;
    flex-shrink: 0;
  }

  .controls button {
    flex: 1 1 auto;
  }

  button {
    padding: 0.5rem 1rem;
    background: var(--bg-secondary);
    color: var(--text-primary);
    border: none;
    border-radius: 4px;
    cursor: pointer;
    font-size: 1rem;
  }

  button:hover:not(:disabled) {
    background: var(--bg-tertiary);
  }

  button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  button:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .status {
    color: var(--text-secondary);
    font-size: 0.9rem;
    flex-shrink: 0;
    overflow-wrap: anywhere;
  }

  .clips-section {
    display: flex;
    flex-direction: column;
    background: var(--bg-secondary);
    padding: 1rem;
    border-radius: 4px;
    overflow: hidden;
    min-width: 0;
    min-height: 0;
  }

  .clips-section h2 {
    flex-shrink: 0;
    margin: 0 0 1rem;
    color: var(--accent);
  }

  .clips-section .placeholder {
    flex-shrink: 0;
  }

  .clip-list {
    list-style: none;
    padding: 0;
    margin: 0;
    overflow-y: auto;
    flex: 1;
    min-height: 0;
  }

  .clip-item {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 0.5rem;
    margin-bottom: 0.5rem;
    background: var(--bg-primary);
    border-radius: 4px;
    border-left: 3px solid var(--accent);
  }

  .clip-info {
    flex: 1;
    min-width: 0;
  }

  .delete-btn {
    flex-shrink: 0;
    width: 28px;
    height: 28px;
    padding: 0;
    margin-left: 0.5rem;
    background: transparent;
    color: #888;
    font-size: 1.2rem;
    line-height: 1;
    border: none;
    border-radius: 4px;
    cursor: pointer;
    display: flex;
    align-items: center;
    justify-content: center;
  }

  .delete-btn:hover:not(:disabled) {
    background: var(--danger);
    color: var(--danger-text);
  }

  .clip-name {
    font-size: 0.85rem;
    word-break: break-all;
  }

  .clip-time {
    font-size: 0.8rem;
    color: var(--text-secondary);
    margin-top: 0.25rem;
    overflow-wrap: anywhere;
  }

  .toast {
    position: fixed;
    bottom: 2rem;
    left: 50%;
    transform: translateX(-50%);
    padding: 0.75rem 1.5rem;
    width: max-content;
    max-width: calc(100vw - 2rem);
    box-sizing: border-box;
    overflow-wrap: anywhere;
    pointer-events: none;
    border-radius: 6px;
    font-size: 0.9rem;
    z-index: 10050;
    animation: fadeIn 0.2s ease-out;
  }

  .toast-success {
    background: #2d6a4f;
    color: #d8f3dc;
  }

  .toast-error {
    background: #9b2226;
    color: #fec89a;
  }

  @media (max-width: 48rem) {
    .main-layout {
      grid-template-columns: minmax(0, 1fr);
      grid-template-rows: minmax(16rem, 3fr) minmax(10rem, 2fr);
    }
  }

  @keyframes fadeIn {
    from { opacity: 0; transform: translateX(-50%) translateY(10px); }
    to { opacity: 1; transform: translateX(-50%) translateY(0); }
  }
</style>
