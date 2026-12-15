import { authToken } from '../api/token';
import { uiPrefs } from '../appearance.svelte';
import type { WhisperTranscribeRequest, WhisperWorkerResponse } from './whisper.worker';

export type DictationPhase = 'idle' | 'recording' | 'loading-model' | 'transcribing';

export interface DictationController {
  readonly phase: DictationPhase;
  readonly elapsedSecs: number;
  readonly loadProgress: number | null;
  readonly statusLabel: string;
  toggle(): void;
  stop(): void;
  destroy(): void;
}

export interface DictationOptions {
  onTranscript: (text: string) => void;
  onError: (msg: string) => void;
}

const TARGET_SAMPLE_RATE = 16_000;
const MIN_AUDIO_SAMPLES = Math.floor(TARGET_SAMPLE_RATE * 0.25);

/** Mix multi-channel PCM to mono and linearly resample to 16 kHz Float32Array. */
export function resampleTo16kMono(
  channels: readonly Float32Array[],
  inputSampleRate: number,
): Float32Array {
  if (channels.length === 0 || !Number.isFinite(inputSampleRate) || inputSampleRate <= 0) {
    return new Float32Array(0);
  }
  const first = channels[0];
  if (!first || first.length === 0) {
    return new Float32Array(0);
  }
  const inputLen = first.length;

  let mono: Float32Array;
  if (channels.length === 1) {
    mono = first;
  } else {
    mono = new Float32Array(inputLen);
    const invCount = 1 / channels.length;
    for (let i = 0; i < inputLen; i++) {
      let sum = 0;
      for (let c = 0; c < channels.length; c++) {
        sum += channels[c]?.[i] ?? 0;
      }
      mono[i] = sum * invCount;
    }
  }

  if (inputSampleRate === TARGET_SAMPLE_RATE) {
    // Return an owned copy when passing through a single channel so transferable buffers never detach caller memory.
    return channels.length === 1 ? new Float32Array(mono) : mono;
  }

  const ratio = inputSampleRate / TARGET_SAMPLE_RATE;
  const outLen = Math.max(1, Math.round(inputLen / ratio));
  const out = new Float32Array(outLen);
  const lastIdx = inputLen - 1;

  for (let i = 0; i < outLen; i++) {
    const pos = i * ratio;
    const lo = Math.min(Math.floor(pos), lastIdx);
    const hi = Math.min(lo + 1, lastIdx);
    const frac = pos - lo;
    const a = mono[lo] ?? 0;
    const b = mono[hi] ?? a;
    out[i] = a + (b - a) * frac;
  }

  return out;
}

/** Format elapsed recording seconds as `m:ss` (e.g. `0:04`, `1:12`). */
export function formatElapsed(seconds: number): string {
  const safe = Number.isFinite(seconds) && seconds > 0 ? Math.floor(seconds) : 0;
  const mins = Math.floor(safe / 60);
  const secs = safe % 60;
  return `${mins}:${secs < 10 ? '0' : ''}${secs}`;
}

/** Map a Web Speech API `SpeechRecognitionErrorEvent.error` code to an actionable message. */
export function webSpeechErrorMessage(errorCode: string): string {
  switch (errorCode) {
    case 'network':
      return 'Browser speech recognition failed due to a network or speech-service error. Switch to Local Whisper in Settings > Voice for offline dictation.';
    case 'service-not-allowed':
      return 'Browser speech recognition is blocked or unavailable in this browser/webview. Switch to Local Whisper in Settings > Voice for offline dictation.';
    case 'not-allowed':
      return 'Microphone permission was denied. Allow microphone access in your browser or OS settings and try again.';
    case 'audio-capture':
      return 'No microphone was detected or audio capture failed. Check your input device and try again.';
    case 'no-speech':
      return 'No speech was detected. Try speaking closer to your microphone.';
    default:
      return `Browser speech recognition failed (${errorCode || 'unknown error'}). Try Local Whisper in Settings > Voice.`;
  }
}

interface SpeechRecognitionResultItem {
  readonly transcript: string;
}

interface SpeechRecognitionResultLike {
  readonly isFinal: boolean;
  readonly length: number;
  readonly [index: number]: SpeechRecognitionResultItem | undefined;
}

interface SpeechRecognitionResultListLike {
  readonly length: number;
  readonly [index: number]: SpeechRecognitionResultLike | undefined;
}

interface SpeechRecognitionEventLike {
  readonly resultIndex: number;
  readonly results: SpeechRecognitionResultListLike;
}

interface SpeechRecognitionErrorEventLike {
  readonly error: string;
}

interface SpeechRecognitionLike {
  continuous: boolean;
  interimResults: boolean;
  lang: string;
  onresult: ((ev: SpeechRecognitionEventLike) => void) | null;
  onerror: ((ev: SpeechRecognitionErrorEventLike) => void) | null;
  onend: (() => void) | null;
  start(): void;
  stop(): void;
}

type SpeechRecognitionCtor = new () => SpeechRecognitionLike;

function getSpeechRecognitionCtor(): SpeechRecognitionCtor | null {
  if (typeof window === 'undefined') return null;
  const raw: unknown =
    Reflect.get(window, 'SpeechRecognition') ?? Reflect.get(window, 'webkitSpeechRecognition');
  return typeof raw === 'function' ? (raw as SpeechRecognitionCtor) : null;
}

function getAudioContextCtor(): (new () => AudioContext) | null {
  if (typeof window === 'undefined') return null;
  const raw: unknown =
    Reflect.get(window, 'AudioContext') ?? Reflect.get(window, 'webkitAudioContext');
  return typeof raw === 'function' ? (raw as new () => AudioContext) : null;
}

function pickRecorderMimeType(): string | undefined {
  if (typeof MediaRecorder === 'undefined' || typeof MediaRecorder.isTypeSupported !== 'function') {
    return undefined;
  }
  const candidates = [
    'audio/webm;codecs=opus',
    'audio/webm',
    'audio/mp4',
    'audio/ogg;codecs=opus',
  ];
  for (const mime of candidates) {
    if (MediaRecorder.isTypeSupported(mime)) return mime;
  }
  return undefined;
}

function micAccessErrorMessage(err: unknown): string {
  if (err instanceof DOMException) {
    if (err.name === 'NotAllowedError' || err.name === 'PermissionDeniedError') {
      return 'Microphone permission was denied. Allow microphone access in your browser or OS settings and try again.';
    }
    if (err.name === 'NotFoundError' || err.name === 'DevicesNotFoundError') {
      return 'No microphone was found. Connect a microphone and try again.';
    }
    if (err.name === 'NotReadableError' || err.name === 'TrackStartError') {
      return 'Your microphone is busy or unreadable. Close other apps using it and try again.';
    }
  }
  const detail = err instanceof Error ? err.message : String(err);
  return `Could not access microphone: ${detail}`;
}

interface PendingJob {
  resolve: (text: string) => void;
  reject: (err: Error) => void;
  onProgress: (pct: number) => void;
}

let sharedWorker: Worker | null = null;
let nextJobId = 0;
const pendingJobs = new Map<number, PendingJob>();
const loadedModels = new Set<string>();

function isWorkerResponse(v: unknown): v is WhisperWorkerResponse {
  if (typeof v !== 'object' || v === null) return false;
  const o = v as Partial<WhisperWorkerResponse>;
  return typeof o.id === 'number' && (o.type === 'progress' || o.type === 'result' || o.type === 'error');
}

function failAllPendingJobs(err: Error): void {
  for (const job of pendingJobs.values()) {
    job.reject(err);
  }
  pendingJobs.clear();
  sharedWorker = null;
}

function getWhisperWorker(): Worker {
  if (sharedWorker) return sharedWorker;
  const worker = new Worker(new URL('./whisper.worker.ts', import.meta.url), {
    type: 'module',
  });
  worker.onmessage = (ev: MessageEvent) => {
    const data: unknown = ev.data;
    if (!isWorkerResponse(data)) return;
    const job = pendingJobs.get(data.id);
    if (!job) return;
    if (data.type === 'progress') {
      job.onProgress(data.progress);
      return;
    }
    pendingJobs.delete(data.id);
    if (data.type === 'result') {
      job.resolve(data.text);
    } else {
      job.reject(new Error(data.message || 'Local Whisper transcription failed.'));
    }
  };
  worker.onerror = (ev: ErrorEvent) => {
    worker.terminate();
    failAllPendingJobs(new Error(ev.message || 'Whisper worker crashed unexpectedly.'));
  };
  sharedWorker = worker;
  return worker;
}

function transcribeWithWorker(
  audio: Float32Array,
  modelId: string,
  language: string,
  onProgress: (pct: number) => void,
): Promise<string> {
  const worker = getWhisperWorker();
  const id = ++nextJobId;
  return new Promise<string>((resolve, reject) => {
    pendingJobs.set(id, {
      resolve: (text) => {
        loadedModels.add(modelId);
        resolve(text);
      },
      reject,
      onProgress,
    });
    const req: WhisperTranscribeRequest = {
      id,
      type: 'transcribe',
      audio,
      modelId,
      language,
      origin: window.location.origin,
      token: authToken(),
    };
    worker.postMessage(req, [audio.buffer]);
  });
}

async function decodeBlobTo16kMono(blob: Blob): Promise<Float32Array> {
  const AudioCtx = getAudioContextCtor();
  if (!AudioCtx) {
    throw new Error('AudioContext is not supported in this browser.');
  }
  const arrayBuf = await blob.arrayBuffer();
  const ctx = new AudioCtx();
  try {
    const decoded = await ctx.decodeAudioData(arrayBuf);
    const channels: Float32Array[] = [];
    for (let c = 0; c < decoded.numberOfChannels; c++) {
      channels.push(decoded.getChannelData(c));
    }
    return resampleTo16kMono(channels, decoded.sampleRate);
  } finally {
    void ctx.close();
  }
}

export function createDictationController(opts: DictationOptions): DictationController {
  let phase: DictationPhase = $state('idle');
  let elapsedSecs = $state(0);
  let loadProgress: number | null = $state(null);

  let destroyed = false;
  let starting = false;
  let cancelPendingCapture = false;
  let elapsedTimer: ReturnType<typeof setInterval> | null = null;

  let activeStream: MediaStream | null = null;
  let activeRecorder: MediaRecorder | null = null;
  let activeRecognition: SpeechRecognitionLike | null = null;

  function clearTimer(): void {
    if (elapsedTimer !== null) {
      clearInterval(elapsedTimer);
      elapsedTimer = null;
    }
  }

  function startTimer(): void {
    clearTimer();
    elapsedSecs = 0;
    elapsedTimer = setInterval(() => {
      elapsedSecs += 1;
    }, 1000);
  }

  function releaseStream(): void {
    if (activeStream) {
      for (const track of activeStream.getTracks()) {
        track.stop();
      }
      activeStream = null;
    }
  }

  function resetToIdle(): void {
    clearTimer();
    phase = 'idle';
    elapsedSecs = 0;
    loadProgress = null;
  }

  async function processRecordedBlob(blob: Blob): Promise<void> {
    if (destroyed || blob.size === 0) {
      resetToIdle();
      return;
    }

    const modelId = uiPrefs.voiceModel;
    const language = uiPrefs.voiceLanguage;

    try {
      const pcm = await decodeBlobTo16kMono(blob);
      if (destroyed) return;

      if (pcm.length < MIN_AUDIO_SAMPLES) {
        resetToIdle();
        return;
      }

      if (loadedModels.has(modelId)) {
        phase = 'transcribing';
        loadProgress = null;
      } else {
        phase = 'loading-model';
        loadProgress = null;
      }

      const rawText = await transcribeWithWorker(pcm, modelId, language, (pct) => {
        if (destroyed) return;
        if (pct >= 100) {
          phase = 'transcribing';
          loadProgress = null;
        } else {
          phase = 'loading-model';
          loadProgress = pct;
        }
      });

      if (destroyed) return;
      resetToIdle();

      const cleaned = rawText.trim();
      if (cleaned && cleaned !== '[BLANK_AUDIO]') {
        opts.onTranscript(cleaned);
      }
    } catch (err: unknown) {
      if (destroyed) return;
      resetToIdle();
      const message = err instanceof Error ? err.message : String(err);
      opts.onError(`Voice transcription failed: ${message}`);
    }
  }

  async function startLocalRecording(): Promise<void> {
    if (
      typeof navigator === 'undefined' ||
      !navigator.mediaDevices ||
      typeof navigator.mediaDevices.getUserMedia !== 'function'
    ) {
      opts.onError('Microphone capture is not available in this browser or context.');
      return;
    }
    if (typeof MediaRecorder === 'undefined') {
      opts.onError('Audio recording (MediaRecorder) is not supported in this browser.');
      return;
    }

    starting = true;
    cancelPendingCapture = false;

    let stream: MediaStream;
    try {
      stream = await navigator.mediaDevices.getUserMedia({ audio: true });
    } catch (err: unknown) {
      starting = false;
      if (!destroyed) {
        opts.onError(micAccessErrorMessage(err));
      }
      return;
    }

    starting = false;
    if (destroyed || cancelPendingCapture) {
      for (const track of stream.getTracks()) {
        track.stop();
      }
      cancelPendingCapture = false;
      return;
    }

    activeStream = stream;
    const chunks: Blob[] = [];
    const mimeType = pickRecorderMimeType();
    let recorder: MediaRecorder;
    try {
      recorder = mimeType ? new MediaRecorder(stream, { mimeType }) : new MediaRecorder(stream);
    } catch (err: unknown) {
      releaseStream();
      const detail = err instanceof Error ? err.message : String(err);
      opts.onError(`Could not start audio recorder: ${detail}`);
      return;
    }

    activeRecorder = recorder;
    recorder.ondataavailable = (ev: BlobEvent) => {
      if (ev.data && ev.data.size > 0) {
        chunks.push(ev.data);
      }
    };
    recorder.onerror = () => {
      clearTimer();
      releaseStream();
      activeRecorder = null;
      resetToIdle();
      if (!destroyed) {
        opts.onError('Audio recording stopped unexpectedly.');
      }
    };
    recorder.onstop = () => {
      const shouldDiscard = destroyed || cancelPendingCapture;
      cancelPendingCapture = false;
      activeRecorder = null;
      releaseStream();
      if (shouldDiscard) {
        resetToIdle();
        return;
      }
      const recordedType = recorder.mimeType || mimeType || 'audio/webm';
      const blob = new Blob(chunks, { type: recordedType });
      void processRecordedBlob(blob);
    };

    phase = 'recording';
    loadProgress = null;
    startTimer();
    try {
      recorder.start();
    } catch (err: unknown) {
      clearTimer();
      activeRecorder = null;
      releaseStream();
      resetToIdle();
      if (!destroyed) {
        const detail = err instanceof Error ? err.message : String(err);
        opts.onError(`Could not start audio recording: ${detail}`);
      }
    }
  }

  function startWebSpeech(): void {
    const SpeechCtor = getSpeechRecognitionCtor();
    if (!SpeechCtor) {
      opts.onError(webSpeechErrorMessage('service-not-allowed'));
      return;
    }
    try {
      const rec = new SpeechCtor();
      rec.continuous = true;
      rec.interimResults = false;
      rec.lang =
        uiPrefs.voiceLanguage === 'auto'
          ? (typeof navigator !== 'undefined' ? navigator.language : '') || 'en-US'
          : uiPrefs.voiceLanguage;

      rec.onresult = (ev: SpeechRecognitionEventLike) => {
        if (destroyed) return;
        let spoken = '';
        for (let i = ev.resultIndex; i < ev.results.length; i++) {
          const res = ev.results[i];
          if (res?.isFinal && res[0]?.transcript) {
            spoken += res[0].transcript;
          }
        }
        const cleaned = spoken.trim();
        if (cleaned) {
          opts.onTranscript(cleaned);
        }
      };

      rec.onerror = (ev: SpeechRecognitionErrorEventLike) => {
        if (activeRecognition !== rec) return;
        activeRecognition = null;
        resetToIdle();
        if (!destroyed) {
          opts.onError(webSpeechErrorMessage(ev.error));
        }
      };

      rec.onend = () => {
        if (activeRecognition === rec) {
          activeRecognition = null;
        }
        if (phase === 'recording') {
          resetToIdle();
        }
      };

      activeRecognition = rec;
      phase = 'recording';
      loadProgress = null;
      startTimer();
      rec.start();
    } catch (err: unknown) {
      activeRecognition = null;
      resetToIdle();
      const detail = err instanceof Error ? err.message : String(err);
      opts.onError(`Could not start voice dictation: ${detail}`);
    }
  }

  function stop(): void {
    if (starting) {
      cancelPendingCapture = true;
      return;
    }
    if (activeRecorder) {
      clearTimer();
      const rec = activeRecorder;
      if (rec.state !== 'inactive') {
        rec.stop();
      } else {
        activeRecorder = null;
        resetToIdle();
      }
      releaseStream();
      return;
    }
    if (activeRecognition) {
      const rec = activeRecognition;
      activeRecognition = null;
      resetToIdle();
      rec.stop();
    }
  }

  function toggle(): void {
    if (destroyed || uiPrefs.voiceEngine === 'off') return;
    if (phase === 'loading-model' || phase === 'transcribing') return;
    if (phase === 'recording' || starting) {
      stop();
      return;
    }
    if (uiPrefs.voiceEngine === 'webspeech') {
      startWebSpeech();
    } else {
      void startLocalRecording();
    }
  }

  function destroy(): void {
    destroyed = true;
    cancelPendingCapture = true;
    clearTimer();
    if (activeRecorder) {
      const rec = activeRecorder;
      activeRecorder = null;
      if (rec.state !== 'inactive') {
        try {
          rec.stop();
        } catch {
          // Recorder already stopped.
        }
      }
      releaseStream();
    } else {
      releaseStream();
    }
    if (activeRecognition) {
      const rec = activeRecognition;
      activeRecognition = null;
      try {
        rec.stop();
      } catch {
        // Recognition already stopped.
      }
    }
    phase = 'idle';
    elapsedSecs = 0;
    loadProgress = null;
  }

  return {
    get phase() {
      return phase;
    },
    get elapsedSecs() {
      return elapsedSecs;
    },
    get loadProgress() {
      return loadProgress;
    },
    get statusLabel() {
      if (phase === 'loading-model') {
        return loadProgress !== null
          ? `Downloading Whisper ${loadProgress}%…`
          : 'Loading Whisper…';
      }
      if (phase === 'transcribing') {
        return 'Transcribing…';
      }
      if (phase === 'recording') {
        return formatElapsed(elapsedSecs);
      }
      return '';
    },
    toggle,
    stop,
    destroy,
  };
}
