import {
  env,
  pipeline,
  type AutomaticSpeechRecognitionPipeline,
  type ProgressInfo,
} from '@huggingface/transformers';

export interface WhisperTranscribeRequest {
  id: number;
  type: 'transcribe';
  audio: Float32Array;
  modelId: string;
  language: string;
  origin: string;
  token: string | null;
}

export type WhisperWorkerResponse =
  | { id: number; type: 'progress'; progress: number }
  | { id: number; type: 'result'; text: string }
  | { id: number; type: 'error'; message: string };

const baseFetch = globalThis.fetch.bind(globalThis);
let activeOrigin = '';
let activeToken: string | null = null;

function requestUrl(input: RequestInfo | URL): string {
  if (typeof input === 'string') return input;
  if (input instanceof URL) return input.href;
  return input.url;
}

function authedFetch(input: RequestInfo | URL, init?: RequestInit): Promise<Response> {
  const url = requestUrl(input);
  if (activeOrigin && url.startsWith(`${activeOrigin}/api/voice/models/`)) {
    const headers = new Headers(
      init?.headers ?? (input instanceof Request ? input.headers : undefined),
    );
    if (activeToken) {
      headers.set('Authorization', `Bearer ${activeToken}`);
    }
    return baseFetch(input, {
      ...init,
      headers,
      credentials: 'same-origin',
    });
  }
  return baseFetch(input, init);
}

// Wrap both globalThis.fetch and env.fetch (transformers captures DEFAULT_FETCH at module load).
globalThis.fetch = authedFetch;
env.fetch = authedFetch;

let wasmReady: Promise<void> | null = null;
const pipelines = new Map<string, Promise<AutomaticSpeechRecognitionPipeline>>();

function post(msg: WhisperWorkerResponse): void {
  self.postMessage(msg);
}

async function fetchOrtPair(
  baseUrl: string,
  stem: string,
): Promise<{ mjs: ArrayBuffer; wasm: ArrayBuffer } | null> {
  const [mjsRes, wasmRes] = await Promise.all([
    authedFetch(`${baseUrl}${stem}.mjs`),
    authedFetch(`${baseUrl}${stem}.wasm`),
  ]);
  if (!mjsRes.ok || !wasmRes.ok) return null;
  const [mjs, wasm] = await Promise.all([mjsRes.arrayBuffer(), wasmRes.arrayBuffer()]);
  return { mjs, wasm };
}

function ensureWasmAssets(origin: string): Promise<void> {
  if (wasmReady) return wasmReady;
  const task = (async () => {
    const ortVersion = env.backends.onnx.versions?.web;
    const wasmEnv = env.backends.onnx.wasm;
    if (!ortVersion || !wasmEnv) return;

    // Cross-origin isolation (COOP/COEP) is not enabled on localhost, so keep WASM single-threaded.
    wasmEnv.numThreads = 1;
    if (typeof WebAssembly === 'undefined') return;

    const baseUrl = `${origin}/api/voice/models/ort/${ortVersion}/`;
    const pair =
      (await fetchOrtPair(baseUrl, 'ort-wasm-simd-threaded.asyncify')) ??
      (await fetchOrtPair(baseUrl, 'ort-wasm-simd-threaded'));
    if (!pair) {
      throw new Error(`Could not load ONNX Runtime Web assets from ${baseUrl}`);
    }

    const mjsUrl = URL.createObjectURL(new Blob([pair.mjs], { type: 'text/javascript' }));
    // Pass the raw ArrayBuffer via `wasmBinary` instead of a `blob:` URL so Emscripten never
    // calls `fetch('blob:...')` (which is blocked under strict `connect-src 'self'` CSP).
    wasmEnv.wasmBinary = pair.wasm;
    wasmEnv.wasmPaths = { mjs: mjsUrl };
  })();

  wasmReady = task.catch((err: unknown) => {
    wasmReady = null;
    throw err;
  });
  return wasmReady;
}

function getTranscriber(
  modelId: string,
  onProgress: (pct: number) => void,
): Promise<AutomaticSpeechRecognitionPipeline> {
  const cached = pipelines.get(modelId);
  if (cached) return cached;

  const fileBytes = new Map<string, { loaded: number; total: number }>();
  let lastPct = -1;
  let sawTotal = false;

  const emit = (pct: number): void => {
    const rounded = Math.max(0, Math.min(100, Math.round(pct)));
    if (rounded !== lastPct) {
      lastPct = rounded;
      onProgress(rounded);
    }
  };

  const progress_callback = (info: ProgressInfo): void => {
    if (info.status === 'progress_total') {
      sawTotal = true;
      emit(info.progress);
      return;
    }
    if (info.status === 'progress' && !sawTotal) {
      if (info.total > 0) {
        fileBytes.set(info.file, { loaded: info.loaded, total: info.total });
        let loaded = 0;
        let total = 0;
        for (const entry of fileBytes.values()) {
          loaded += entry.loaded;
          total += entry.total;
        }
        if (total > 0) {
          emit((loaded / total) * 100);
          return;
        }
      }
      if (typeof info.progress === 'number' && Number.isFinite(info.progress)) {
        emit(info.progress);
      }
    }
  };

  const pending = pipeline('automatic-speech-recognition', modelId, {
    dtype: 'q8',
    device: 'wasm',
    progress_callback,
  })
    .then((pipe) => {
      if (lastPct >= 0 && lastPct < 100) {
        emit(100);
      }
      return pipe;
    })
    .catch((err: unknown) => {
      pipelines.delete(modelId);
      throw err;
    });

  pipelines.set(modelId, pending);
  return pending;
}

async function handleTranscribe(req: WhisperTranscribeRequest): Promise<void> {
  activeOrigin = req.origin;
  activeToken = req.token;

  env.allowLocalModels = false;
  env.allowRemoteModels = true;
  env.remoteHost = `${req.origin}/api/voice/models/`;
  env.useBrowserCache = false;
  env.useWasmCache = false;

  await ensureWasmAssets(req.origin);

  const transcriber = await getTranscriber(req.modelId, (progress) => {
    post({ id: req.id, type: 'progress', progress });
  });

  const isEnglishOnly = req.modelId.endsWith('.en');
  const options = isEnglishOnly
    ? {}
    : {
        language: req.language === 'auto' ? undefined : req.language,
        task: 'transcribe',
      };

  const output = await transcriber(req.audio, options);
  const text = Array.isArray(output)
    ? output.map((item) => item.text).join(' ')
    : output.text;

  post({ id: req.id, type: 'result', text: text.trim() });
}

function isTranscribeRequest(v: unknown): v is WhisperTranscribeRequest {
  if (typeof v !== 'object' || v === null) return false;
  const o = v as Partial<WhisperTranscribeRequest>;
  return (
    o.type === 'transcribe' &&
    typeof o.id === 'number' &&
    o.audio instanceof Float32Array &&
    typeof o.modelId === 'string' &&
    typeof o.language === 'string' &&
    typeof o.origin === 'string'
  );
}

self.addEventListener('message', (ev: MessageEvent) => {
  const data: unknown = ev.data;
  if (!isTranscribeRequest(data)) return;
  void handleTranscribe(data).catch((err: unknown) => {
    const message = err instanceof Error ? err.message : String(err);
    post({ id: data.id, type: 'error', message });
  });
});
