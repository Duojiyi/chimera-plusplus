import React, {
  createContext,
  useContext,
  useState,
  useEffect,
  useCallback,
  useRef,
} from "react";
import type { UpdateInfo } from "../lib/updater";
import { checkForUpdate } from "../lib/updater";
import { settingsApi } from "@/lib/api/settings";
import { extractErrorMessage } from "@/utils/errorUtils";
import { isTauri } from "@tauri-apps/api/core";
import { observeTransfer } from "@/lib/downloadStatus";
import { toast } from "sonner";

export interface UpdateDownloadProgress {
  phase?: "transfer" | "preparing";
  generation?: number | null;
  downloaded: number;
  total: number | null;
}

export type UpdateErrorOperation = "check" | "mode" | "stage" | "install";
export type UpdateDelivery = "unknown" | "portable" | "installer";

export type InstallUpdateOutcome =
  "started" | "opened_releases" | "unavailable" | "busy";

export interface UpdateContextValue {
  // 更新状态
  hasUpdate: boolean;
  delivery: UpdateDelivery;
  updateInfo: UpdateInfo | null;
  isChecking: boolean;
  isInstalling: boolean;
  error: string | null;
  errorOperation: UpdateErrorOperation | null;
  lastCheckedAt: number | null;
  downloadProgress: UpdateDownloadProgress | null;
  /** 已在后台下载完成、可直接安装的版本号；未暂存时为 null。 */
  stagedVersion: string | null;
  /** 后台暂存是否正在进行。 */
  isStaging: boolean;

  // 提示状态
  isDismissed: boolean;
  dismissUpdate: () => void;

  // 操作方法
  checkUpdate: () => Promise<boolean>;
  installUpdate: () => Promise<InstallUpdateOutcome>;
  resetDismiss: () => void;
}

const DEFAULT_UPDATE_CONTEXT: UpdateContextValue = {
  hasUpdate: false,
  delivery: "unknown",
  updateInfo: null,
  isChecking: false,
  isInstalling: false,
  error: null,
  errorOperation: null,
  lastCheckedAt: null,
  downloadProgress: null,
  stagedVersion: null,
  isStaging: false,
  isDismissed: false,
  dismissUpdate: () => undefined,
  checkUpdate: async () => false,
  installUpdate: async () => "unavailable",
  resetDismiss: () => undefined,
};

const UpdateContext = createContext<UpdateContextValue>(DEFAULT_UPDATE_CONTEXT);

const DISMISSED_VERSION_KEY = "chimera:update:dismissedVersion";
const LEGACY_DISMISSED_KEYS = [
  "ccswitch:update:dismissedVersion",
  "dismissedUpdateVersion",
] as const;
const LAST_CHECKED_KEY = "chimera:update:lastCheckedAt";
const LEGACY_LAST_CHECKED_KEY = "ccswitch:update:lastCheckedAt";

// Persistence is best-effort: unavailable storage must not break updates.
function readStorage(key: string): string | null {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

function writeStorage(key: string, value: string): boolean {
  try {
    localStorage.setItem(key, value);
    return true;
  } catch {
    return false;
  }
}

function removeStorage(key: string): void {
  try {
    localStorage.removeItem(key);
  } catch {
    // Keep using the in-memory state when storage is unavailable.
  }
}

function readDismissedVersion(): string | null {
  const current = readStorage(DISMISSED_VERSION_KEY);
  if (current) return current;
  for (const key of LEGACY_DISMISSED_KEYS) {
    const legacy = readStorage(key);
    if (!legacy) continue;
    if (writeStorage(DISMISSED_VERSION_KEY, legacy)) {
      LEGACY_DISMISSED_KEYS.forEach(removeStorage);
    }
    return legacy;
  }
  return null;
}

/** How stale a successful check may get before we run another one. */
export const UPDATE_CHECK_INTERVAL_MS = 15 * 60 * 1000;

/**
 * How often to *evaluate* staleness. Deliberately much shorter than the
 * interval itself: when the timer period equals the staleness threshold, a few
 * milliseconds of timer drift make the tick land just before the threshold, it
 * skips, and the next opportunity is a whole period later — so a 15-minute
 * interval silently becomes 30. Polling a coarse condition on a fine timer
 * keeps the real spacing at ~15 min. Each tick is an integer comparison unless
 * a check is actually due, so this costs nothing.
 */
export const UPDATE_CHECK_POLL_MS = 60 * 1000;

export function UpdateProvider({ children }: { children: React.ReactNode }) {
  const [hasUpdate, setHasUpdate] = useState(false);
  const [delivery, setDelivery] = useState<UpdateDelivery>("unknown");
  const [updateInfo, setUpdateInfo] = useState<UpdateInfo | null>(null);
  const [isChecking, setIsChecking] = useState(false);
  const [isInstalling, setIsInstalling] = useState(false);
  const [installInfo, setInstallInfo] = useState<UpdateInfo | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [errorOperation, setErrorOperation] =
    useState<UpdateErrorOperation | null>(null);
  const [lastCheckedAt, setLastCheckedAt] = useState<number | null>(() => {
    const current = readStorage(LAST_CHECKED_KEY);
    const legacy = readStorage(LEGACY_LAST_CHECKED_KEY);
    const stored = Number(current ?? legacy);
    if (!current && legacy && Number.isFinite(stored) && stored > 0) {
      if (writeStorage(LAST_CHECKED_KEY, legacy)) {
        removeStorage(LEGACY_LAST_CHECKED_KEY);
      }
    }
    return Number.isFinite(stored) && stored > 0 ? stored : null;
  });
  const lastCheckedAtRef = useRef(lastCheckedAt);
  const dismissedVersionRef = useRef<string | null | undefined>(undefined);
  const getDismissedVersion = useCallback(() => {
    // Once loaded, memory remains authoritative even if persistence fails.
    if (dismissedVersionRef.current === undefined) {
      dismissedVersionRef.current = readDismissedVersion();
    }
    return dismissedVersionRef.current;
  }, []);
  const [isDismissed, setIsDismissed] = useState(false);
  const [downloadProgress, setDownloadProgress] =
    useState<UpdateDownloadProgress | null>(null);
  const [stagingProgress, setStagingProgress] =
    useState<UpdateDownloadProgress | null>(null);
  const [stagedVersion, setStagedVersion] = useState<string | null>(null);
  const [isStaging, setIsStaging] = useState(false);

  // 从 localStorage 读取已关闭的版本
  useEffect(() => {
    const current = updateInfo?.availableVersion;
    if (!current) return;

    setIsDismissed(getDismissedVersion() === current);
  }, [updateInfo?.availableVersion, getDismissedVersion]);

  // An in-app update that Windows only finishes after a restart (a file
  // was in use): say so once instead of offering the same update again.
  useEffect(() => {
    if (!isTauri()) return;
    let active = true;
    void Promise.resolve()
      .then(() => settingsApi.takeUnfinishedUpdate())
      .then((version) => {
        if (!active || !version) return;
        toast.warning(`更新到 v${version} 尚未完成`, {
          description:
            "安装时有文件被占用，Windows 会在重启电脑后完成替换。请重启电脑；如果之后仍是旧版本，再点一次更新。",
          duration: Infinity,
        });
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, []);

  const isCheckingRef = useRef(false);
  const isInstallingRef = useRef(false);
  const handoffRef = useRef(false);
  const stagingTask = useRef<Promise<void> | null>(null);
  const stageAttemptedRef = useRef<string | null>(null);
  const stageSeqRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      stageSeqRef.current += 1;
    };
  }, []);

  const checkUpdate = useCallback(async () => {
    if (!isTauri()) return false;
    if (isCheckingRef.current) return false;
    isCheckingRef.current = true;
    setIsChecking(true);
    setError(null);
    setErrorOperation(null);

    try {
      const result = await checkForUpdate({ timeout: 30000 });

      if (result.status === "available") {
        // Resolve the installation type before publishing an available version.
        // Only a positive installer-mode result authorizes staging a package.
        let mode: UpdateDelivery = "unknown";
        try {
          const portable = await settingsApi.isPortable();
          if (typeof portable !== "boolean") throw new Error("missing mode");
          mode = portable ? "portable" : "installer";
        } catch {
          setError("无法识别安装方式，已暂停自动下载。请重新检查。");
          setErrorOperation("mode");
        }
        if (mode !== "installer") {
          stageSeqRef.current += 1;
          stageAttemptedRef.current = null;
          setIsStaging(false);
          setStagingProgress(null);
        }
        setDelivery(mode);
        setHasUpdate(true);
        setUpdateInfo(result.info);
        setStagedVersion((current) =>
          mode === "installer" && current === result.info.availableVersion
            ? current
            : null,
        );

        setIsDismissed(getDismissedVersion() === result.info.availableVersion);
        const checkedAt = Date.now();
        lastCheckedAtRef.current = checkedAt;
        setLastCheckedAt(checkedAt);
        writeStorage(LAST_CHECKED_KEY, String(checkedAt));
        return true; // 有更新
      } else {
        setHasUpdate(false);
        setUpdateInfo(null);
        setStagedVersion(null);
        stageAttemptedRef.current = null;
        if (!isInstallingRef.current) {
          stageSeqRef.current += 1;
          setIsStaging(false);
          setStagingProgress(null);
        }
        setIsDismissed(false);
        const checkedAt = Date.now();
        lastCheckedAtRef.current = checkedAt;
        setLastCheckedAt(checkedAt);
        writeStorage(LAST_CHECKED_KEY, String(checkedAt));
        return false; // 已是最新
      }
    } catch (err) {
      console.error("检查更新失败:", err);
      // Tauri commands reject with plain strings, not Error objects; keep the
      // backend's reason (for example a timeout) instead of a generic label.
      setError(extractErrorMessage(err) || "检查更新失败");
      setErrorOperation("check");
      throw err; // 抛出错误让调用方处理
    } finally {
      setIsChecking(false);
      isCheckingRef.current = false;
    }
  }, [getDismissedVersion]);

  const dismissUpdate = useCallback(() => {
    setIsDismissed(true);
    if (updateInfo?.availableVersion) {
      dismissedVersionRef.current = updateInfo.availableVersion;
      if (writeStorage(DISMISSED_VERSION_KEY, updateInfo.availableVersion)) {
        LEGACY_DISMISSED_KEYS.forEach(removeStorage);
      }
    }
  }, [updateInfo?.availableVersion]);

  const resetDismiss = useCallback(() => {
    setIsDismissed(false);
    dismissedVersionRef.current = null;
    removeStorage(DISMISSED_VERSION_KEY);
    LEGACY_DISMISSED_KEYS.forEach(removeStorage);
  }, []);

  // Pre-download only for confirmed installer builds so pressing
  // 立即更新 installs immediately instead of waiting on a ~13 MB download.
  //
  // Deliberately not gated on isDismissed: dismissing means "stop nagging me",
  // not "never install". Staging anyway means the install is instant whenever
  // they do choose to. It costs one download per version, not per check.
  useEffect(() => {
    if (!isTauri() || isInstallingRef.current || handoffRef.current) return;
    const version = updateInfo?.availableVersion;
    if (!hasUpdate || !version || delivery !== "installer") {
      setIsStaging(false);
      return;
    }
    if (stagedVersion === version) {
      setIsStaging(false);
      return;
    }
    if (stageAttemptedRef.current === version) return;

    stageAttemptedRef.current = version;
    const seq = ++stageSeqRef.current;
    setIsStaging(true);
    setStagingProgress(null);
    stagingTask.current = observeTransfer(
      (progress) => {
        if (mountedRef.current && stageSeqRef.current === seq)
          setStagingProgress(progress);
      },
      (attempt) => settingsApi.stageUpdateDownload(attempt, version),
    )
      .then((staged) => {
        if (!mountedRef.current || stageSeqRef.current !== seq) return;
        setStagedVersion(staged === version ? staged : null);
      })
      .catch((err) => {
        if (!mountedRef.current || stageSeqRef.current !== seq) return;
        if (isInstallingRef.current) return;
        console.error("预下载更新失败:", err);
        setError(extractErrorMessage(err) || "预下载更新失败");
        setErrorOperation("stage");
      })
      .finally(() => {
        if (mountedRef.current && stageSeqRef.current === seq) {
          setIsStaging(false);
          setStagingProgress(null);
        }
      });
  }, [
    hasUpdate,
    updateInfo?.availableVersion,
    stagedVersion,
    isInstalling,
    delivery,
  ]);

  const installUpdate = useCallback(async (): Promise<InstallUpdateOutcome> => {
    if (!isTauri()) return "unavailable";
    if (isInstallingRef.current || isCheckingRef.current) return "busy";
    if (!updateInfo?.availableVersion || delivery === "unknown")
      return "unavailable";

    isInstallingRef.current = true;
    setInstallInfo(updateInfo);
    setIsInstalling(true);
    try {
      // 便携版没有可用的 updater 安装器，跳到发布页手动下载，避免直接安装
      // 把运行中的绿色版文件替换掉。
      if (delivery === "portable" || (await settingsApi.isPortable())) {
        setDelivery("portable");
        setStagedVersion(null);
        await settingsApi.openExternal(
          "https://github.com/Duojiyi/chimera-plusplus/releases",
        );
        return "opened_releases";
      }

      const requestedVersion = updateInfo?.availableVersion;
      if (!requestedVersion) return "unavailable";
      setError(null);
      setErrorOperation(null);

      // The staging command includes an async preflight before taking its lock.
      // Join it here so a click during that gap can't fetch a second package.
      await stagingTask.current;
      if (!mountedRef.current) return "unavailable";
      setDownloadProgress(null);
      const installed = await observeTransfer(
        (progress) => {
          if (mountedRef.current) setDownloadProgress(progress);
        },
        (attempt) =>
          settingsApi.installUpdateAndRestart(attempt, requestedVersion),
      );
      if (!installed) {
        setHasUpdate(false);
        setUpdateInfo(null);
        setStagedVersion(null);
        stageAttemptedRef.current = null;
        await checkUpdate();
        return "unavailable";
      }
      handoffRef.current = true;
      return "started";
    } catch (err) {
      if (extractErrorMessage(err) === "app-update-version-changed") {
        setDownloadProgress(null);
        setStagedVersion(null);
        await checkUpdate();
        return "unavailable";
      }
      console.error("安装应用更新失败:", err);
      setError(extractErrorMessage(err) || "应用更新失败");
      setErrorOperation("install");
      // The install takes the staged package out of the backend slot before it
      // can fail, so a retry downloads again; stop offering an instant install.
      setStagedVersion(null);
      throw err;
    } finally {
      setDownloadProgress(null);
      isInstallingRef.current = false;
      setIsInstalling(false);
      setInstallInfo(null);
    }
  }, [checkUpdate, updateInfo, delivery]);

  // Check shortly after launch and periodically while the app remains open.
  useEffect(() => {
    if (!isTauri()) return;
    const checkIfDue = () => {
      if (document.visibilityState !== "visible") return;
      const stored = Number(readStorage(LAST_CHECKED_KEY));
      const lastSuccessfulCheck = Math.max(
        lastCheckedAtRef.current ?? 0,
        Number.isFinite(stored) && stored > 0 ? stored : 0,
      );
      if (Date.now() - lastSuccessfulCheck >= UPDATE_CHECK_INTERVAL_MS) {
        checkUpdate().catch(console.error);
      }
    };
    const timer = setTimeout(() => {
      checkUpdate().catch(console.error);
    }, 1000);
    const interval = window.setInterval(checkIfDue, UPDATE_CHECK_POLL_MS);
    window.addEventListener("focus", checkIfDue);
    document.addEventListener("visibilitychange", checkIfDue);

    return () => {
      clearTimeout(timer);
      window.clearInterval(interval);
      window.removeEventListener("focus", checkIfDue);
      document.removeEventListener("visibilitychange", checkIfDue);
    };
  }, [checkUpdate]);

  const value: UpdateContextValue = {
    hasUpdate: hasUpdate || installInfo !== null,
    delivery,
    updateInfo: installInfo ?? updateInfo,
    isChecking,
    isInstalling,
    error,
    errorOperation,
    lastCheckedAt,
    downloadProgress: downloadProgress ?? stagingProgress,
    stagedVersion,
    isStaging,
    isDismissed,
    dismissUpdate,
    checkUpdate,
    installUpdate,
    resetDismiss,
  };

  return (
    <UpdateContext.Provider value={value}>{children}</UpdateContext.Provider>
  );
}

export function useUpdate() {
  return useContext(UpdateContext);
}
