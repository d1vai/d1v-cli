// A bridge can come back before a previous read times out. Only the newest
// request may update this part of the panel. Never replay writes on reconnect.
export function panelRead() {
  let revision = 0;
  let error = null;
  return {
    get error() { return error; },
    clear() {
      revision++;
      error = null;
    },
    async run(read, apply, onError) {
      const current = ++revision;
      error = null;
      try {
        const value = await read();
        if (current === revision) apply(value);
      } catch (failure) {
        if (current === revision && !onError?.(failure)) error = failure.message;
      }
    },
  };
}
