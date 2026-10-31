export function startFetch(url, headerValues, range, timeoutMs, onHead, onChunk, onComplete, onError) {
  const controller = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, timeoutMs);
  const headers = new Headers(headerValues);
  if (range !== null && range !== undefined) headers.set('Range', range);
  const run = async () => {
    try {
      const response = await fetch(url, {
        method: 'GET',
        headers,
        cache: 'no-store',
        redirect: 'manual',
        signal: controller.signal,
      });
      if (response.type === 'opaqueredirect' || (response.status >= 300 && response.status < 400)) {
        onError('redirect');
        return;
      }
      onHead({
        status: response.status,
        contentRange: response.headers.get('Content-Range'),
      });
      if (!response.body) {
        onError('streaming');
        return;
      }
      const reader = response.body.getReader();
      while (true) {
        const next = await reader.read();
        if (next.done) break;
        if (next.value) onChunk(next.value);
      }
      onComplete();
    } catch (error) {
      if (timedOut) onError('timeout');
      else if (controller.signal.aborted) onError('cancelled');
      else onError('network');
    } finally {
      clearTimeout(timer);
    }
  };
  void run();
  return controller;
}
