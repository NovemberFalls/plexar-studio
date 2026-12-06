// Cache only identified conversations; fresh responses always verify native identity.

interface TranscriptPage {
  session_id?: string | null;
  messages: unknown[];
}

interface CacheEntry {
  page: TranscriptPage;
  top: unknown;
}

export const historyCache = new Map<string, CacheEntry>();

export function clearTranscriptCache(): void {
  historyCache.clear();
}

export function remember(
  id: string,
  page: TranscriptPage | null | undefined,
  top: unknown,
): void {
  if (!page?.session_id || !page.messages.length) {
    historyCache.delete(id);
    return;
  }
  const serialized = JSON.stringify(page);
  if (serialized.length > 1024 * 1024 || page.messages.length > 300) {
    historyCache.delete(id);
    return;
  }
  historyCache.delete(id);
  historyCache.set(id, { page, top });
  while (historyCache.size > 8) {
    const oldestKey = historyCache.keys().next().value;
    if (oldestKey === undefined) break;
    historyCache.delete(oldestKey);
  }
}
