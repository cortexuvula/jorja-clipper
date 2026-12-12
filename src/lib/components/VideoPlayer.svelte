<script lang="ts">
  import { onMount, tick, untrack } from 'svelte';
  import { listen, type UnlistenFn } from '@tauri-apps/api/event';
  import { api } from '$lib/api';

  interface Props {
    videoPath?: string;
    streamUrl?: string;
    loadId?: number;
    isOpening?: boolean;
    probedDuration?: number;
    onPositionChange?: (position: number, duration: number) => void;
    settingsOpen?: boolean;
  }

  let {
    videoPath = '',
    streamUrl = '',
    loadId = 0,
    isOpening = false,
    probedDuration = 0,
    onPositionChange,
    settingsOpen = false,
  }: Props = $props();

  let videoElement = $state<HTMLVideoElement | undefined>(undefined);
  let duration = $state(0);
  let currentTime = $state(0);
  let paused = $state(true);
  let metadataLoaded = $state(false);
  let activeStreamUrl = $state('');
  let playbackError = $state<string | null>(null);
  let isRetrying = $state(false);
  let retryCount = $state(0);

  // Conversion progress state
  let isConverting = $state(false);
  let conversionProgress = $state(0);
  let isTranscoding = $state(false);

  function withCacheBuster(url: string, key: string): string {
    if (!url) return '';
    const sep = url.includes('?') ? '&' : '?';
    return `${url}${sep}cb=${encodeURIComponent(key)}`;
  }

  // Reset playback state whenever a new video is loaded (including reopening the same file).
  $effect(() => {
    const currentLoadId = loadId;
    const currentStreamUrl = streamUrl;
    const currentPath = videoPath;

    currentTime = 0;
    duration = 0;
    paused = true;
    metadataLoaded = false;
    playbackError = null;
    isRetrying = false;
    retryCount = 0;

    if (currentPath && currentStreamUrl) {
      activeStreamUrl = withCacheBuster(currentStreamUrl, `${currentLoadId}-0`);
    } else if (currentPath) {
      activeStreamUrl = '';
      playbackError = 'No stream URL available for this video.';
    } else {
      activeStreamUrl = '';
      const el = untrack(() => videoElement);
      if (el) {
        el.pause();
        el.removeAttribute('src');
        el.load();
      }
    }
  });

  // Tie conversion overlay cleanup to openVideo() settling so timeouts never leave
  // the overlay stuck and Phase 3 ffprobe never flashes the previous video.
  $effect(() => {
    if (!isOpening) {
      isConverting = false;
      conversionProgress = 0;
      isTranscoding = false;
    }
  });

  // Update parent when position or duration changes, without clobbering freshly probed
  // duration with 0 before <video> metadata has loaded.
  $effect(() => {
    if (videoPath && onPositionChange) {
      const effectiveDuration =
        metadataLoaded && Number.isFinite(duration) && duration > 0
          ? duration
          : probedDuration;
      onPositionChange(currentTime, effectiveDuration);
    }
  });

  // Listen for conversion events and keyboard shortcuts
  onMount(() => {
    let mounted = true;
    const unlisteners: UnlistenFn[] = [];

    const registerListener = <T>(eventName: string, handler: (payload: T) => void) => {
      listen<T>(eventName, (event) => handler(event.payload))
        .then((unlisten) => {
          if (!mounted) {
            unlisten();
          } else {
            unlisteners.push(unlisten);
          }
        })
        .catch((err) => {
          console.error(`Failed to register ${eventName} listener:`, err);
        });
    };

    registerListener<number>('conversion-started', () => {
      if (!isOpening) return;
      if (videoElement && !videoElement.paused) {
        videoElement.pause();
      }
      isConverting = true;
      conversionProgress = 0;
      isTranscoding = false;
    });

    registerListener<number>('conversion-progress', (payload) => {
      if (!isOpening) return;
      const pct = Number.isFinite(payload) ? payload : 0;
      conversionProgress = Math.max(0, Math.min(100, pct));
    });

    registerListener<string>('conversion-completed', () => {
      if (!isOpening) return;
      conversionProgress = 100;
      isTranscoding = false;
    });

    registerListener<string>('conversion-failed', (payload) => {
      isConverting = false;
      conversionProgress = 0;
      isTranscoding = false;
      console.error('Conversion failed:', payload);
    });

    registerListener<void>('conversion-fallback', () => {
      if (!isOpening) return;
      isTranscoding = true;
    });

    const handleKeydown = (e: KeyboardEvent) => {
      if (
        settingsOpen ||
        isConverting ||
        isOpening ||
        playbackError ||
        !videoPath ||
        !activeStreamUrl ||
        !videoElement
      ) {
        return;
      }

      if (e.ctrlKey || e.metaKey || e.altKey) {
        return;
      }

      const target = e.target;
      if (target instanceof HTMLElement) {
        if (
          target instanceof HTMLInputElement ||
          target instanceof HTMLTextAreaElement ||
          target instanceof HTMLSelectElement ||
          target.isContentEditable ||
          target.closest('[contenteditable="true"], [contenteditable=""]') ||
          target instanceof HTMLVideoElement ||
          target instanceof HTMLButtonElement ||
          target instanceof HTMLAnchorElement ||
          target.closest('button, a, video')
        ) {
          return;
        }
      }

      if (e.code === 'Space') {
        if (e.repeat) return;
        e.preventDefault();
        togglePlayPause();
      } else if (e.code === 'ArrowLeft') {
        e.preventDefault();
        seek(e.shiftKey ? -1 : -5);
      } else if (e.code === 'ArrowRight') {
        e.preventDefault();
        seek(e.shiftKey ? 1 : 5);
      }
    };

    window.addEventListener('keydown', handleKeydown);

    return () => {
      mounted = false;
      for (const unlisten of unlisteners) {
        unlisten();
      }
      window.removeEventListener('keydown', handleKeydown);
    };
  });

  function onLoadedMetadata() {
    if (!videoElement) return;
    const elDuration = videoElement.duration;
    duration = Number.isFinite(elDuration) && elDuration > 0 ? elDuration : probedDuration;
    currentTime = Number.isFinite(videoElement.currentTime) ? videoElement.currentTime : 0;
    paused = videoElement.paused;
    metadataLoaded = true;
    playbackError = null;
  }

  function onTimeUpdate() {
    if (!videoElement) return;
    if (Number.isFinite(videoElement.currentTime)) {
      currentTime = videoElement.currentTime;
    }
  }

  function onVideoError() {
    if (!videoElement) return;
    const mediaErr = videoElement.error;
    const codeMessages: Record<number, string> = {
      1: 'Video loading was aborted.',
      2: 'A network error interrupted video playback.',
      3: 'Failed to decode video stream.',
      4: 'Video format or source is not supported.',
    };
    const detail = mediaErr
      ? (mediaErr.message || codeMessages[mediaErr.code] || `Media error (code ${mediaErr.code})`)
      : 'Failed to load video.';
    playbackError = detail;
    paused = true;
  }

  async function retryPlayback() {
    if (isRetrying || isOpening || isConverting || !videoPath) return;
    const expectedLoadId = loadId;
    isRetrying = true;
    playbackError = null;
    try {
      const freshUrl = await api.startVideoServer();
      if (loadId !== expectedLoadId) return;
      retryCount += 1;
      activeStreamUrl = withCacheBuster(freshUrl, `${loadId}-${retryCount}`);
      await tick();
      if (loadId !== expectedLoadId) return;
      videoElement?.load();
    } catch (err) {
      if (loadId !== expectedLoadId) return;
      console.error('Failed to restart video server:', err);
      playbackError = err instanceof Error ? err.message : String(err);
    } finally {
      if (loadId === expectedLoadId) {
        isRetrying = false;
      }
    }
  }

  function togglePlayPause() {
    if (!videoElement || isConverting || isOpening || !activeStreamUrl) return;
    if (videoElement.paused) {
      videoElement.play().catch((err) => {
        if (
          (err instanceof DOMException && err.name === 'AbortError') ||
          (err as { name?: string } | null | undefined)?.name === 'AbortError'
        ) {
          return;
        }
        console.error('Failed to play video:', err);
        paused = true;
        playbackError = err instanceof Error ? err.message : 'Unable to play video.';
      });
    } else {
      videoElement.pause();
    }
  }

  function seek(seconds: number) {
    if (!videoElement || isConverting || isOpening || !activeStreamUrl) return;
    const elDuration = videoElement.duration;
    if (!Number.isFinite(elDuration) || elDuration <= 0) return;
    const baseTime = Number.isFinite(videoElement.currentTime) ? videoElement.currentTime : 0;
    const newTime = Math.max(0, Math.min(elDuration, baseTime + seconds));
    videoElement.currentTime = newTime;
    currentTime = newTime;
  }
</script>

<div class="video-container">
  {#if isConverting}
    <div class="conversion-overlay" role="status" aria-live="polite">
      <div class="conversion-info">
        <svg width="48" height="48" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
          <circle cx="12" cy="12" r="10"></circle>
          <polyline points="12 6 12 12 16 14"></polyline>
        </svg>
        <p class="conversion-title">Converting video for playback...</p>
        <p class="conversion-subtitle">{isTranscoding ? 'Re-encoding required — this may take several minutes' : 'This may take a few minutes'}</p>
        <div class="progress-bar">
          <div class="progress-fill" style="width: {conversionProgress}%"></div>
        </div>
        <p class="progress-text">{conversionProgress.toFixed(0)}%</p>
      </div>
    </div>
  {/if}
  <!-- Keep the current player mounted so a failed conversion preserves its position. -->
  {#if videoPath}
    {#if activeStreamUrl}
      <video
        bind:this={videoElement}
        src={activeStreamUrl}
        controls
        inert={isConverting || isOpening}
        onloadedmetadata={onLoadedMetadata}
        ontimeupdate={onTimeUpdate}
        onplay={() => { paused = false; playbackError = null; }}
        onpause={() => { paused = true; }}
        onended={() => { paused = true; }}
        onerror={onVideoError}
        class="video-element"
      >
        <track kind="captions" />
      </video>
    {/if}
    {#if playbackError && !isConverting}
      <div class="playback-error-overlay" role="alert">
        <p class="playback-error-title">Playback Error</p>
        <p class="playback-error-message">{playbackError}</p>
        <button type="button" class="retry-button" onclick={retryPlayback} disabled={isRetrying || isOpening}>
          {isRetrying ? 'Retrying...' : 'Retry'}
        </button>
      </div>
    {:else if paused && activeStreamUrl && !isConverting}
      <button type="button" class="play-button" onclick={togglePlayPause} aria-label="Play" disabled={isOpening}>
        <svg width="48" height="48" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
          <polygon points="5 3 19 12 5 21 5 3"></polygon>
        </svg>
      </button>
    {/if}
  {:else}
    <div class="placeholder">
      <svg width="64" height="64" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
        <rect x="2" y="2" width="20" height="20" rx="2.18" ry="2.18"></rect>
        <line x1="7" y1="2" x2="7" y2="22"></line>
        <line x1="17" y1="2" x2="17" y2="22"></line>
        <line x1="2" y1="12" x2="22" y2="12"></line>
        <line x1="2" y1="7" x2="7" y2="7"></line>
        <line x1="2" y1="17" x2="7" y2="17"></line>
        <line x1="17" y1="17" x2="22" y2="17"></line>
        <line x1="17" y1="7" x2="22" y2="7"></line>
      </svg>
      <p>No video loaded</p>
      <p class="hint">Press O to open a video file</p>
    </div>
  {/if}
</div>

<style>
  .video-container {
    width: 100%;
    height: 100%;
    max-height: 100%;
    background: #000;
    border-radius: 8px;
    overflow: hidden;
    display: flex;
    align-items: center;
    justify-content: center;
    flex: 1;
    min-height: 0;
    position: relative;
  }

  .video-element {
    width: 100%;
    height: 100%;
    object-fit: contain;
  }

  .conversion-overlay {
    position: absolute;
    inset: 0;
    background: rgba(0, 0, 0, 0.9);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 10;
    padding: 1rem;
    overflow-y: auto;
    box-sizing: border-box;
  }

  .conversion-info {
    text-align: center;
    color: #e0e0e0;
    width: 100%;
    max-width: 25rem;
    flex-shrink: 0;
    margin: auto;
  }

  .conversion-info svg {
    width: 2rem;
    height: 2rem;
    margin-bottom: 0.5rem;
    opacity: 0.7;
  }

  .conversion-title {
    font-size: 1.25rem;
    font-weight: 600;
    margin: 0 0 0.5rem;
  }

  .conversion-subtitle {
    font-size: 0.875rem;
    color: #888;
    margin: 0 0 1rem;
  }

  .progress-bar {
    width: 100%;
    height: 8px;
    background: #333;
    border-radius: 4px;
    overflow: hidden;
    margin-bottom: 0.5rem;
  }

  .progress-fill {
    height: 100%;
    background: linear-gradient(90deg, #e94560 0%, #f06292 100%);
    transition: width 0.3s ease;
  }

  .progress-text {
    font-size: 0.875rem;
    color: #888;
    margin: 0.5rem 0 0;
  }

  .playback-error-overlay {
    position: absolute;
    inset: 0;
    background: rgba(0, 0, 0, 0.85);
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: flex-start;
    text-align: center;
    padding: clamp(1rem, 3vw, 2rem);
    color: #e0e0e0;
    z-index: 8;
    overflow-y: auto;
  }

  .playback-error-title {
    font-size: 1.2rem;
    font-weight: 600;
    color: var(--accent, #e94560);
    margin: auto 0 0.5rem;
    flex-shrink: 0;
  }

  .playback-error-message {
    font-size: 0.9rem;
    color: #ccc;
    margin: 0 0 1.5rem;
    max-width: 420px;
    word-break: break-word;
    flex-shrink: 0;
  }

  .retry-button {
    padding: 0.5rem 1.5rem;
    background: var(--accent, #e94560);
    color: #fff;
    border: none;
    border-radius: 4px;
    font-size: 0.95rem;
    cursor: pointer;
    flex-shrink: 0;
    margin-bottom: auto;
  }

  .retry-button:hover:not(:disabled) {
    filter: brightness(1.1);
  }

  .retry-button:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .placeholder {
    text-align: center;
    color: #666;
    max-height: 100%;
    padding: 1rem;
    overflow-y: auto;
    box-sizing: border-box;
  }

  .placeholder svg {
    margin-bottom: 1rem;
    opacity: 0.5;
  }

  .placeholder p {
    margin: 0.5rem 0;
  }

  .hint {
    font-size: 0.875rem;
    opacity: 0.7;
  }

  .play-button {
    position: absolute;
    top: 50%;
    left: 50%;
    transform: translate(-50%, -50%);
    background: rgba(0, 0, 0, 0.6);
    border: none;
    border-radius: 50%;
    width: 80px;
    height: 80px;
    display: flex;
    align-items: center;
    justify-content: center;
    cursor: pointer;
    color: #fff;
    transition: background 0.2s ease;
    z-index: 5;
  }

  .play-button:hover {
    background: rgba(0, 0, 0, 0.8);
  }

  button:focus-visible {
    outline: 2px solid var(--accent, #e94560);
    outline-offset: 2px;
  }

  .play-button svg {
    margin-left: 4px;
  }
</style>
