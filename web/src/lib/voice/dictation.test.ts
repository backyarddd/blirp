import { describe, expect, it } from 'vitest';
import {
  formatElapsed,
  resampleTo16kMono,
  webSpeechErrorMessage,
} from './dictation.svelte';

describe('resampleTo16kMono', () => {
  it('returns empty Float32Array for empty input or invalid sample rate', () => {
    expect(resampleTo16kMono([], 16000).length).toBe(0);
    expect(resampleTo16kMono([new Float32Array(0)], 16000).length).toBe(0);
    expect(resampleTo16kMono([new Float32Array([0.5])], 0).length).toBe(0);
    expect(resampleTo16kMono([new Float32Array([0.5])], -48000).length).toBe(0);
  });

  it('passes through 16kHz mono audio without altering samples', () => {
    const src = new Float32Array([0, 0.25, -0.5, 1, -1]);
    const out = resampleTo16kMono([src], 16000);
    expect(out).not.toBe(src);
    expect(Array.from(out)).toEqual(Array.from(src));
  });

  it('averages stereo channels to mono at 16kHz', () => {
    const left = new Float32Array([1, 0.5, -1, 0]);
    const right = new Float32Array([-1, 0.5, 0, 0.8]);
    const out = resampleTo16kMono([left, right], 16000);
    expect(out.length).toBe(4);
    expect(out[0]).toBeCloseTo(0, 5);
    expect(out[1]).toBeCloseTo(0.5, 5);
    expect(out[2]).toBeCloseTo(-0.5, 5);
    expect(out[3]).toBeCloseTo(0.4, 5);
  });

  it('downsamples 48kHz audio to 16kHz with linear interpolation', () => {
    const len48k = 4800; // 0.1s at 48kHz -> 1600 samples at 16kHz
    const ramp = new Float32Array(len48k);
    for (let i = 0; i < len48k; i++) {
      ramp[i] = i / (len48k - 1);
    }
    const out = resampleTo16kMono([ramp], 48000);
    expect(out.length).toBe(1600);
    expect(out[0]).toBeCloseTo(0, 5);
    expect(out[800]).toBeCloseTo((800 * 3) / (len48k - 1), 4);
    expect(out[1599]).toBeCloseTo((1599 * 3) / (len48k - 1), 4);
  });

  it('mixes stereo and downsamples 48kHz to 16kHz', () => {
    const left = new Float32Array(48).fill(0.8);
    const right = new Float32Array(48).fill(0.2);
    const out = resampleTo16kMono([left, right], 48000);
    expect(out.length).toBe(16);
    for (const sample of out) {
      expect(sample).toBeCloseTo(0.5, 5);
    }
  });
});

describe('formatElapsed', () => {
  it('formats zero, single-digit, and multi-minute durations as m:ss', () => {
    expect(formatElapsed(0)).toBe('0:00');
    expect(formatElapsed(4)).toBe('0:04');
    expect(formatElapsed(59)).toBe('0:59');
    expect(formatElapsed(60)).toBe('1:00');
    expect(formatElapsed(72)).toBe('1:12');
    expect(formatElapsed(605)).toBe('10:05');
  });

  it('clamps negative, fractional, and non-finite inputs safely', () => {
    expect(formatElapsed(-5)).toBe('0:00');
    expect(formatElapsed(4.9)).toBe('0:04');
    expect(formatElapsed(Number.NaN)).toBe('0:00');
    expect(formatElapsed(Number.POSITIVE_INFINITY)).toBe('0:00');
  });
});

describe('webSpeechErrorMessage', () => {
  it('recommends Local Whisper for network and service-not-allowed errors', () => {
    const net = webSpeechErrorMessage('network');
    expect(net).toMatch(/network/i);
    expect(net).toMatch(/Local Whisper/i);

    const svc = webSpeechErrorMessage('service-not-allowed');
    expect(svc).toMatch(/unavailable|blocked/i);
    expect(svc).toMatch(/Local Whisper/i);
  });

  it('returns actionable messages for not-allowed, audio-capture, and no-speech', () => {
    expect(webSpeechErrorMessage('not-allowed')).toMatch(/permission/i);
    expect(webSpeechErrorMessage('audio-capture')).toMatch(/microphone/i);
    expect(webSpeechErrorMessage('no-speech')).toMatch(/no speech/i);
  });

  it('includes the error code for unknown errors', () => {
    const msg = webSpeechErrorMessage('aborted');
    expect(msg).toContain('aborted');
    expect(msg).toMatch(/Local Whisper/i);
  });
});
