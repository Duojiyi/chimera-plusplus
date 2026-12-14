import { open } from "@tauri-apps/plugin-dialog";
import { useState } from "react";
import { errorText } from "@/lib/operationReceipt";

export type PortablePaths = { program: string; data: string };

// UX reference: Wangnov/Codex-App-Manager WinHome.tsx (1d3da7d4, MIT).
// Keep choosing a new destination distinct from selecting an existing payload.
export function CodexPortablePaths({
  paths,
  currentRoot,
  locked,
  installed,
  dirty,
  change,
  save,
  discard,
  busy,
}: {
  paths: PortablePaths;
  currentRoot?: string;
  locked: boolean;
  installed: boolean;
  dirty: boolean;
  change: (value: PortablePaths) => void;
  save: () => Promise<void>;
  discard: () => void;
  busy: (value: boolean) => void;
}) {
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  const update = (field: keyof PortablePaths, value: string) => {
    setError("");
    change({ ...paths, [field]: value });
  };
  const browse = async (field: keyof PortablePaths, label: string) => {
    busy(true);
    setError("");
    try {
      const selected = await open({
        directory: true,
        multiple: false,
        title:
          field === "program" ? "选择独立的空目录作为程序目录" : `选择${label}`,
      });
      if (typeof selected === "string") update(field, selected);
    } catch (reason) {
      setError(errorText(reason));
    } finally {
      busy(false);
    }
  };
  const submit = async () => {
    if (!dirty || locked || saving) return;
    setSaving(true);
    setError("");
    try {
      await save();
    } catch (reason) {
      setError(errorText(reason));
    } finally {
      setSaving(false);
    }
  };
  return (
    <section
      className="runtime-card runtime-portable-paths"
      aria-label="免安装版目录"
    >
      <header className="runtime-card-head">
        <h3>免安装版目录</h3>
      </header>
      {(
        [
          ["program", "程序目录"],
          ["data", "Codex 数据目录"],
        ] as const
      ).map(([field, label]) => {
        const disabled = locked || saving || (field === "program" && installed);
        return (
          <div key={field} className="runtime-path-row">
            <label htmlFor={`runtime-path-${field}`}>{label}</label>
            <input
              id={`runtime-path-${field}`}
              type="text"
              value={paths[field]}
              disabled={disabled}
              spellCheck={false}
              title={
                paths[field] ||
                (field === "program" ? currentRoot : "%USERPROFILE%\\.codex")
              }
              placeholder={
                field === "program"
                  ? currentRoot || "留空使用默认位置"
                  : "%USERPROFILE%\\.codex"
              }
              onChange={(event) => update(field, event.target.value)}
            />
            <button
              type="button"
              className="secondary"
              disabled={disabled}
              aria-label={`浏览${label}`}
              onClick={() => void browse(field, label)}
            >
              浏览
            </button>
            <button
              type="button"
              className="secondary"
              disabled={disabled || !paths[field]}
              aria-label={`恢复默认${label}`}
              onClick={() => update(field, "")}
            >
              默认
            </button>
          </div>
        );
      })}
      <p className="runtime-source-note">
        {installed
          ? "升级沿用当前程序目录，不会搬移已安装的程序。"
          : "程序目录请选独立的空文件夹，不要与数据目录互相包含。"}
        数据目录用于从 Chimera++ 启动的
        Codex（CODEX_HOME），不含所有系统缓存。切换前请关闭 Codex
        并备份；旧数据不会自动迁移。
      </p>
      {error && <p role="alert">{error}</p>}
      {dirty && (
        <div className="runtime-path-actions">
          <button
            type="button"
            className="secondary"
            disabled={locked || saving}
            onClick={() => {
              setError("");
              discard();
            }}
          >
            撤销更改
          </button>
          <button
            type="button"
            className="primary"
            disabled={locked || saving}
            onClick={() => void submit()}
          >
            {saving ? "保存中…" : "保存目录"}
          </button>
        </div>
      )}
    </section>
  );
}
