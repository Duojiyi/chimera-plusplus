import { listen } from "@tauri-apps/api/event";

export interface DownloadStatus {
  downloaded: number;
  total: number | null;
  attempt: string;
  version: string;
  phase: "transfer" | "preparing";
  generation?: number | null;
}

let serial = 0;

export async function observeTransfer<T>(
  accept: (status: DownloadStatus) => void,
  start: (attempt: string) => Promise<T>,
): Promise<T> {
  const attempt = `${Date.now()}-${++serial}`;
  let active = true;
  let received = -1;
  let generation = 0;
  let version: string | undefined;
  let stop: (() => void) | undefined;
  try {
    // Failure to subscribe must not prevent a signed upgrade.
    try {
      stop = await listen<DownloadStatus>(
        "app-update-transfer",
        ({ payload }) => {
          const incomingGeneration = payload.generation ?? generation;
          if (
            !active ||
            payload.attempt !== attempt ||
            typeof payload.version !== "string" ||
            !payload.version ||
            (version !== undefined && payload.version !== version) ||
            (payload.phase !== "transfer" && payload.phase !== "preparing") ||
            !Number.isSafeInteger(incomingGeneration) ||
            incomingGeneration < generation ||
            (incomingGeneration === generation &&
              payload.downloaded < received) ||
            !Number.isSafeInteger(payload.downloaded) ||
            payload.downloaded < 0
          )
            return;
          version = payload.version;
          generation = incomingGeneration;
          received = payload.downloaded;
          if (payload.phase === "preparing") active = false;
          accept(payload);
        },
      );
    } catch {
      // Keep the indeterminate state until the command settles.
    }
    return await start(attempt);
  } finally {
    active = false;
    stop?.();
  }
}

export function progressPercent(
  progress: { downloaded: number; total: number | null; phase?: string } | null,
) {
  if (
    !progress?.total ||
    progress.total < progress.downloaded ||
    progress.total <= 0
  )
    return null;
  return progress.phase === "preparing"
    ? 100
    : Math.min(99, Math.floor((progress.downloaded / progress.total) * 100));
}

export function progressBytes(progress: {
  downloaded: number;
  total: number | null;
}) {
  const mb = (n: number) => (n / 1048576).toFixed(1);
  return progress.total
    ? `${mb(progress.downloaded)} / ${mb(progress.total)} MiB`
    : `已下载 ${mb(progress.downloaded)} MiB`;
}
