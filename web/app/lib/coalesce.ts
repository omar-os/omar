/**
 * Collapse a burst of requests for the same refetch into at most one in
 * flight plus one trailing call, started no more often than every
 * `intervalMs`. A live run emits hundreds of diagram events a second; one
 * fetch per event queued thousands of requests behind each other and starved
 * every other request to serve, a workflow switch included.
 *
 * `request(true)` skips the wait, for events that change what the picture is
 * (a checkpoint, a pause, the run ending) rather than only what it shows.
 */
export function coalesce(
  fetch: () => Promise<unknown>,
  intervalMs: number,
): { request: (immediate?: boolean) => void; cancel: () => void } {
  let inFlight = false;
  let wanted = false;
  let urgent = false;
  let cancelled = false;
  let last = -Infinity;
  let timer: ReturnType<typeof setTimeout> | undefined;

  const pump = () => {
    if (cancelled || inFlight || !wanted) return;
    const wait = urgent ? 0 : last + intervalMs - Date.now();
    if (wait > 0) {
      timer ??= setTimeout(() => {
        timer = undefined;
        pump();
      }, wait);
      return;
    }
    clearTimeout(timer);
    timer = undefined;
    wanted = false;
    urgent = false;
    inFlight = true;
    last = Date.now();
    void fetch()
      .catch(() => {})
      .finally(() => {
        inFlight = false;
        pump();
      });
  };

  return {
    request(immediate = false) {
      wanted = true;
      urgent ||= immediate;
      pump();
    },
    cancel() {
      cancelled = true;
      clearTimeout(timer);
      timer = undefined;
    },
  };
}
