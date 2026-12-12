<script lang="ts">
  import { tick, untrack } from 'svelte';
  import type { Settings } from '$lib/types';
  import { open as openDialog } from '@tauri-apps/plugin-dialog';

  interface Props {
    open?: boolean;
    settings: Settings;
    onsave?: (settings: Settings) => Promise<void> | void;
    oncancel?: () => void;
    saveError?: string | null;
  }

  let {
    open = $bindable(false),
    settings = $bindable(),
    onsave,
    oncancel,
    saveError = $bindable<string | null>(null),
  }: Props = $props();

  let isSaving = $state(false);

  // True when the user tried to cancel/close with unsaved changes and is being
  // asked to confirm the discard. Replaces a blocking OS confirm() with an
  // in-app styled prompt consistent with the rest of the UI.
  let pendingDiscard = $state(false);

  // Client-side validation errors
  let validationErrors = $state<Record<string, string>>({});

  // Snapshot of settings taken when the dialog opens, used to detect unsaved
  // changes and confirm before discarding them on cancel/backdrop/Escape.
  let snapshot = $state<string>('');

  let modalEl = $state<HTMLDivElement | undefined>(undefined);
  let confirmEl = $state<HTMLDivElement | undefined>(undefined);
  let wasOpen = false;
  let opener: HTMLElement | null = null;
  let discardOpener: HTMLElement | null = null;

  function settingsSignature(s: Settings): string {
    return JSON.stringify({
      buffer_before: s.buffer_before,
      buffer_after: s.buffer_after,
      clip_key: s.clip_key,
      output_dir: s.output_dir ?? '',
      theme: s.theme,
    });
  }

  function hasUnsavedChanges(): boolean {
    return settingsSignature(settings) !== snapshot;
  }

  // Capture a snapshot only on the false -> true transition of `open` using
  // untrack() so field edits don't re-run this effect and overwrite snapshot.
  $effect.pre(() => {
    if (open && !wasOpen) {
      // Capture focus before the page's controls become inert.
      opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      snapshot = untrack(() => settingsSignature(settings));
      pendingDiscard = false;
      validationErrors = {};
      saveError = null;
      tick().then(() => {
        if (open) modalEl?.focus();
      });
    } else if (!open && wasOpen) {
      pendingDiscard = false;
      validationErrors = {};
      discardOpener = null;
      const focusTarget = opener;
      opener = null;
      tick().then(() => {
        if (!open && focusTarget?.isConnected) focusTarget.focus();
      });
    }
    wasOpen = open;
  });

  function clearFieldError(field?: string) {
    if (field && validationErrors[field]) {
      const { [field]: _, ...rest } = validationErrors;
      validationErrors = rest;
    }
    if (saveError) {
      saveError = null;
    }
  }

  function validate(): boolean {
    const errors: Record<string, string> = {};

    // Buffer validation (must be finite numbers between 0 and 60 seconds)
    if (
      typeof settings.buffer_before !== 'number' ||
      !Number.isFinite(settings.buffer_before) ||
      settings.buffer_before < 0 ||
      settings.buffer_before > 60
    ) {
      errors.buffer_before = 'Must be between 0 and 60 seconds';
    }
    if (
      typeof settings.buffer_after !== 'number' ||
      !Number.isFinite(settings.buffer_after) ||
      settings.buffer_after < 0 ||
      settings.buffer_after > 60
    ) {
      errors.buffer_after = 'Must be between 0 and 60 seconds';
    }

    // Clip key validation (single Unicode code point, no whitespace/control chars, not 'o'/'O')
    const clipKey = settings.clip_key ?? '';
    const chars = [...clipKey];
    if (chars.length !== 1) {
      errors.clip_key = 'Must be exactly one character';
    } else if (/[\u0000-\u001f\u007f-\u009f]/.test(clipKey) || /\s/.test(clipKey)) {
      errors.clip_key = 'Cannot be whitespace or a control character';
    } else if (clipKey.toLowerCase() === 'o') {
      errors.clip_key = 'Cannot be "O" (reserved for Open Video shortcut)';
    }

    validationErrors = errors;
    return Object.keys(errors).length === 0;
  }

  async function save() {
    if (isSaving || pendingDiscard) return;

    saveError = null;
    if (!validate()) return;

    isSaving = true;
    try {
      const trimmedOutputDir = settings.output_dir?.trim() ?? '';
      const payload: Settings = {
        ...$state.snapshot(settings),
        output_dir: trimmedOutputDir || null,
      };
      await onsave?.(payload);
      settings.output_dir = payload.output_dir;
      snapshot = settingsSignature(settings);
      saveError = null;
      open = false;
    } catch (error) {
      // Keep dialog open and display error inline
      if (!saveError) {
        saveError = error instanceof Error ? error.message : String(error);
      }
      console.error('Failed to save settings:', error);
    } finally {
      isSaving = false;
    }
  }

  // Attempt to close the dialog. If there are unsaved changes, surface an
  // in-app confirmation instead of discarding immediately.
  function requestCancel() {
    if (isSaving || pendingDiscard) return;
    if (hasUnsavedChanges()) {
      discardOpener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      pendingDiscard = true;
      tick().then(() => {
        if (open && pendingDiscard) confirmEl?.focus();
      });
    } else {
      doCancel();
    }
  }

  // Actually discard changes and close.
  function doCancel() {
    pendingDiscard = false;
    validationErrors = {};
    saveError = null;
    oncancel?.();
    open = false;
  }

  // Keep editing — dismiss the discard confirmation.
  function keepEditing() {
    pendingDiscard = false;
    const focusTarget = discardOpener;
    discardOpener = null;
    tick().then(() => {
      if (!open || pendingDiscard) return;
      if (focusTarget?.isConnected && modalEl?.contains(focusTarget)) {
        focusTarget.focus();
      } else {
        modalEl?.focus();
      }
    });
  }

  function handleWindowKeydown(e: KeyboardEvent) {
    if (!open) return;
    if (e.key === 'Tab') {
      const dialog = pendingDiscard ? confirmEl : modalEl;
      if (!dialog) {
        e.preventDefault();
        return;
      }
      const focusable = [...dialog.querySelectorAll<HTMLElement>(
        'button:not(:disabled), input:not(:disabled), select:not(:disabled), textarea:not(:disabled), a[href], [tabindex]:not([tabindex="-1"])'
      )].filter(element => !element.closest('[inert]') && element.getClientRects().length > 0);
      const first = focusable[0];
      const last = focusable[focusable.length - 1];
      const active = document.activeElement;
      if (!first) {
        e.preventDefault();
        dialog.focus();
      } else if (active === dialog || !dialog.contains(active)) {
        e.preventDefault();
        (e.shiftKey ? last : first).focus();
      } else if (e.shiftKey && active === first) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && active === last) {
        e.preventDefault();
        first.focus();
      }
      return;
    }
    if (e.key !== 'Escape') return;
    e.preventDefault();
    e.stopPropagation();
    if (isSaving) return;
    if (pendingDiscard) {
      keepEditing();
    } else {
      requestCancel();
    }
  }

  async function selectDirectory() {
    if (isSaving || pendingDiscard) return;
    try {
      const selected = await openDialog({
        directory: true,
        multiple: false,
      });
      if (typeof selected === 'string') {
        settings.output_dir = selected;
        clearFieldError();
      }
    } catch (error) {
      console.error('Failed to open directory picker:', error);
      saveError = 'Failed to open directory picker: ' + (error instanceof Error ? error.message : String(error));
    }
  }

  function resetToDefaults() {
    if (isSaving || pendingDiscard) return;
    settings.buffer_before = 5.0;
    settings.buffer_after = 5.0;
    settings.clip_key = 'c';
    settings.output_dir = null;
    settings.theme = 'dark';
    validationErrors = {};
    saveError = null;
  }
</script>

<svelte:window onkeydown={handleWindowKeydown} />

{#if open}
  <div
    class="modal-backdrop"
    onclick={(e) => {
      if (e.target === e.currentTarget && !pendingDiscard) {
        requestCancel();
      }
    }}
    role="presentation"
  >
    <div
      bind:this={modalEl}
      class="modal"
      role="dialog"
      aria-modal="true"
      aria-labelledby="settings-dialog-title"
      tabindex="-1"
      inert={pendingDiscard}
    >
      <h2 id="settings-dialog-title">Settings</h2>

      <div class="field">
        <label for="buffer-before">Buffer Before (seconds)</label>
        <input
          id="buffer-before"
          type="number"
          step="0.5"
          min="0"
          max="60"
          bind:value={settings.buffer_before}
          oninput={() => clearFieldError('buffer_before')}
          disabled={isSaving}
          class:error={validationErrors.buffer_before}
        />
        {#if validationErrors.buffer_before}
          <span class="error-text">{validationErrors.buffer_before}</span>
        {/if}
      </div>

      <div class="field">
        <label for="buffer-after">Buffer After (seconds)</label>
        <input
          id="buffer-after"
          type="number"
          step="0.5"
          min="0"
          max="60"
          bind:value={settings.buffer_after}
          oninput={() => clearFieldError('buffer_after')}
          disabled={isSaving}
          class:error={validationErrors.buffer_after}
        />
        {#if validationErrors.buffer_after}
          <span class="error-text">{validationErrors.buffer_after}</span>
        {/if}
      </div>

      <div class="field">
        <label for="clip-key">Clip Hotkey</label>
        <input
          id="clip-key"
          type="text"
          maxlength="1"
          bind:value={settings.clip_key}
          oninput={() => clearFieldError('clip_key')}
          disabled={isSaving}
          class:error={validationErrors.clip_key}
        />
        {#if validationErrors.clip_key}
          <span class="error-text">{validationErrors.clip_key}</span>
        {/if}
      </div>

      <div class="field">
        <label for="output-dir">Output Directory (optional)</label>
        <div class="input-group">
          <input
            id="output-dir"
            type="text"
            bind:value={settings.output_dir}
            oninput={() => clearFieldError()}
            disabled={isSaving}
            placeholder="Leave empty to use video's directory"
          />
          <button type="button" onclick={selectDirectory} class="btn-secondary" disabled={isSaving}>
            Browse
          </button>
        </div>
      </div>

      <div class="field">
        <label for="theme">Theme</label>
        <select id="theme" bind:value={settings.theme} onchange={() => clearFieldError()} disabled={isSaving}>
          <option value="dark">Dark</option>
          <option value="light">Light</option>
        </select>
      </div>

      {#if saveError}
        <div class="save-error" role="alert">
          {saveError}
        </div>
      {/if}

      <div class="actions">
        <button type="button" onclick={resetToDefaults} class="btn-secondary" disabled={isSaving}>
          Reset to Defaults
        </button>
        <button type="button" onclick={requestCancel} disabled={isSaving}>Cancel</button>
        <button type="button" onclick={save} disabled={isSaving}>
          {isSaving ? 'Saving...' : 'Save'}
        </button>
      </div>
    </div>

    {#if pendingDiscard}
      <div
        class="confirm-overlay"
        onclick={(e) => {
          if (e.target === e.currentTarget) {
            keepEditing();
          }
        }}
        role="presentation"
      >
        <div
          bind:this={confirmEl}
          class="confirm-card"
          role="alertdialog"
          aria-modal="true"
          aria-labelledby="confirm-discard-title"
          tabindex="-1"
        >
          <p id="confirm-discard-title" class="confirm-title">Discard unsaved changes?</p>
          <p class="confirm-body">Your edits to these settings will be lost.</p>
          <div class="confirm-actions">
            <button type="button" onclick={keepEditing} class="btn-secondary">Keep editing</button>
            <button type="button" onclick={doCancel} class="btn-danger">Discard</button>
          </div>
        </div>
      </div>
    {/if}
  </div>
{/if}

<style>
  .modal-backdrop {
    position: fixed;
    top: 0;
    left: 0;
    right: 0;
    bottom: 0;
    background: rgba(0, 0, 0, 0.7);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 9999;
    padding: clamp(0.5rem, 2vw, 1rem);
    box-sizing: border-box;
  }

  .modal {
    background: var(--bg-primary);
    padding: clamp(1rem, 4vw, 2rem);
    border-radius: 8px;
    width: 32rem;
    min-width: 0;
    min-height: 0;
    max-width: 100%;
    max-height: 100%;
    overflow-y: auto;
    overscroll-behavior: contain;
    box-sizing: border-box;
    position: relative;
    z-index: 10000;
    outline: none;
  }

  h2 {
    margin-top: 0;
    margin-bottom: 1.5rem;
    color: var(--accent);
  }

  .field {
    margin-bottom: 1rem;
  }

  label {
    display: block;
    margin-bottom: 0.5rem;
    color: var(--text-primary);
  }

  input, select {
    width: 100%;
    padding: 0.5rem;
    background: var(--bg-secondary);
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: 4px;
    font-size: 1rem;
    box-sizing: border-box;
  }

  input.error {
    border-color: var(--accent);
  }

  .error-text {
    display: block;
    color: var(--accent);
    font-size: 0.85rem;
    margin-top: 0.25rem;
  }

  .save-error {
    margin-top: 1rem;
    padding: 0.75rem 1rem;
    background: var(--danger);
    color: var(--danger-text);
    border-radius: 4px;
    font-size: 0.9rem;
    word-break: break-word;
  }

  select {
    cursor: pointer;
  }

  select option {
    background: var(--bg-secondary);
    color: var(--text-primary);
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem;
    justify-content: flex-end;
    margin-top: 2rem;
  }

  .actions button {
    flex: 1 1 auto;
  }

  button {
    padding: 0.5rem 1.5rem;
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

  button:focus-visible, input:focus-visible, select:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  button:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .input-group {
    display: flex;
    gap: 0.5rem;
  }

  .input-group input {
    flex: 1;
    min-width: 0;
  }

  .btn-secondary {
    padding: 0.5rem 1rem;
    background: var(--bg-tertiary);
    color: var(--text-primary);
    border: none;
    border-radius: 4px;
    cursor: pointer;
    font-size: 1rem;
    white-space: nowrap;
  }

  .btn-secondary:hover:not(:disabled) {
    background: var(--bg-secondary);
  }

  .btn-danger {
    background: var(--danger);
    color: var(--danger-text);
  }

  .btn-danger:hover:not(:disabled) {
    filter: brightness(1.1);
  }

  .confirm-overlay {
    position: fixed;
    inset: 0;
    background: rgba(0, 0, 0, 0.55);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 10001;
    padding: clamp(0.5rem, 2vw, 1rem);
    box-sizing: border-box;
  }

  .confirm-card {
    background: var(--bg-primary);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: clamp(1rem, 4vw, 2rem);
    max-width: 360px;
    width: 100%;
    min-width: 0;
    min-height: 0;
    max-height: 100%;
    overflow-y: auto;
    overscroll-behavior: contain;
    box-sizing: border-box;
    text-align: center;
    box-shadow: 0 8px 32px rgba(0, 0, 0, 0.45);
    outline: none;
  }

  .confirm-title {
    font-size: 1.15rem;
    font-weight: 600;
    margin: 0 0 0.5rem;
    color: var(--text-primary);
  }

  .confirm-body {
    font-size: 0.9rem;
    color: var(--text-secondary);
    margin: 0 0 1.5rem;
  }

  .confirm-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem;
    justify-content: center;
  }
</style>
