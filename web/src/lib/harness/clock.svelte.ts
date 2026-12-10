let now = $state(Date.now());
let refCount = 0;
let intervalId: ReturnType<typeof setInterval> | undefined;

export function getSecondNow(): number {
  const current = now;
  return refCount === 0 ? Date.now() : current;
}

export function acquireSecondClock(): () => void {
  refCount += 1;
  if (refCount === 1) {
    now = Date.now();
    intervalId = setInterval(() => {
      now = Date.now();
    }, 1000);
  }
  let released = false;
  return () => {
    if (released) return;
    released = true;
    refCount = Math.max(0, refCount - 1);
    if (refCount === 0 && intervalId !== undefined) {
      clearInterval(intervalId);
      intervalId = undefined;
    }
  };
}
