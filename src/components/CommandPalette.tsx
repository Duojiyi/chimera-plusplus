import React, { useEffect, useId, useMemo, useRef, useState } from "react";
import {
  Gauge,
  Pencil,
  Plus,
  RefreshCw,
  Search,
  Shield,
  type LucideIcon,
} from "lucide-react";
import type { Provider } from "@/types";
import { useDialogFocus } from "@/hooks/useDialogFocus";
import { isOfficialLine } from "@/utils/lineBadge";
import { isMac } from "@/lib/platform";
import {
  extractCodexBaseUrl,
  extractCodexModelName,
} from "@/utils/providerConfigUtils";
import "./CommandPalette.css";
import "@/theme/v3/command-palette.css";

export interface PalettePage {
  id: string;
  label: string;
  icon: LucideIcon;
}

interface CommandPaletteProps {
  isOpen: boolean;
  onClose: () => void;
  providers: Provider[];
  currentProviderId: string | null;
  /** The name each line has in the line list. */
  lineName?: (provider: Provider) => string;
  /** Pages the user can open, in navigation order. */
  pages: PalettePage[];
  onSwitchProvider: (id: string) => void;
  onNavigate: (view: string) => void;
  onAddProvider: () => void;
  onSpeedTestAll?: () => void;
  onEditProvider?: (id: string) => void;
  onRefresh?: () => void;
}

interface PaletteItem {
  id: string;
  group: "线路" | "页面" | "命令";
  title: string;
  subtitle?: string;
  keywords?: string;
  location?: string;
  line?: Provider;
  icon?: LucideIcon;
  current?: boolean;
  /** Edit entries appear once the user types, so the first view stays short. */
  searchOnly?: boolean;
  onSelect: () => void;
  onAltSelect?: () => void;
}

function lineSubtitle(provider: Provider): string {
  const config = String(provider.settingsConfig?.config ?? "");
  const host = extractCodexBaseUrl(config)
    ?.replace(/^https?:\/\//, "")
    .split("/")[0];
  const model = extractCodexModelName(config);
  if (isOfficialLine(provider))
    return model ? `ChatGPT 登录 · ${model}` : "ChatGPT 登录";
  return [host, model].filter(Boolean).join(" · ") || "已保存的线路";
}

export const CommandPalette: React.FC<CommandPaletteProps> = ({
  isOpen,
  onClose,
  providers,
  currentProviderId,
  lineName = (provider) => provider.name,
  pages,
  onSwitchProvider,
  onNavigate,
  onAddProvider,
  onSpeedTestAll,
  onEditProvider,
  onRefresh,
}) => {
  const [query, setQuery] = useState("");
  // -1 until the user types or moves: opening the palette and pressing Enter
  // must not run the first entry (which is a line switch).
  const [selectedIndex, setSelectedIndex] = useState(-1);
  const itemRefs = useRef<(HTMLDivElement | null)[]>([]);
  const dialogRef = useDialogFocus<HTMLDivElement>(onClose, isOpen);
  const idPrefix = useId();

  useEffect(() => {
    if (isOpen) {
      setQuery("");
      setSelectedIndex(-1);
    }
  }, [isOpen]);

  const items = useMemo<PaletteItem[]>(() => {
    const run = (action: () => void) => () => {
      action();
      onClose();
    };
    const list: PaletteItem[] = [];
    // Only lines supplied by the backend; nothing is invented for an empty store.
    for (const provider of providers) {
      const name = lineName(provider);
      const editable = Boolean(onEditProvider) && !isOfficialLine(provider);
      const edit = editable
        ? run(() => onEditProvider?.(provider.id))
        : undefined;
      list.push({
        id: `switch-line-${provider.id}`,
        group: "线路",
        title: `切换到 ${name}`,
        subtitle: lineSubtitle(provider),
        keywords: `Codex ${provider.name}`,
        line: provider,
        current: provider.id === currentProviderId,
        onSelect: run(() => onSwitchProvider(provider.id)),
        onAltSelect: edit,
      });
      if (edit) {
        list.push({
          id: `edit-line-${provider.id}`,
          group: "线路",
          title: `编辑 ${name}`,
          subtitle: "打开线路编辑",
          keywords: provider.name,
          icon: Pencil,
          searchOnly: true,
          onSelect: edit,
        });
      }
    }
    for (const page of pages) {
      const description =
        page.id === "health"
          ? "检查 ~/.codex/config.toml 失效引用"
          : page.label === "Codex 管理"
            ? "本机 · 安装、更新、诊断与回滚"
            : undefined;
      list.push({
        id: `page-${page.id}`,
        group: "页面",
        title: page.label,
        subtitle: description,
        location: description ? "Codex / 本机" : undefined,
        keywords: page.id === "health" ? "Codex config.toml" : undefined,
        icon: page.icon,
        onSelect: run(() => onNavigate(page.id)),
      });
    }
    if (onSpeedTestAll) {
      list.push({
        id: "action-speedtest-all",
        group: "命令",
        title: "测速全部线路",
        keywords: "Codex",
        subtitle: "检查每个请求地址能否连通",
        icon: Gauge,
        onSelect: run(onSpeedTestAll),
      });
    }
    list.push({
      id: "action-add-provider",
      group: "命令",
      title: "添加线路",
      keywords: "Codex",
      subtitle: "填写请求地址、密钥和模型",
      icon: Plus,
      onSelect: run(onAddProvider),
    });
    if (onRefresh) {
      list.push({
        id: "action-refresh",
        group: "命令",
        title: "重新读取线路",
        subtitle: "从本机重新读取线路和当前状态",
        icon: RefreshCw,
        onSelect: run(onRefresh),
      });
    }
    return list;
  }, [
    providers,
    currentProviderId,
    lineName,
    pages,
    onSwitchProvider,
    onNavigate,
    onAddProvider,
    onSpeedTestAll,
    onRefresh,
    onEditProvider,
    onClose,
  ]);

  const filteredItems = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return items.filter((item) => !item.searchOnly);
    const matches = items.filter((item) =>
      [item.title, item.subtitle, item.keywords, item.group]
        .filter(Boolean)
        .join(" ")
        .toLowerCase()
        .includes(q),
    );
    return matches.sort(
      (a, b) => Number(Boolean(b.current)) - Number(Boolean(a.current)),
    );
  }, [items, query]);

  useEffect(() => {
    // A typed query selects its best match; an empty one selects nothing.
    setSelectedIndex(query.trim() ? 0 : -1);
  }, [query]);

  useEffect(() => {
    if (selectedIndex >= filteredItems.length) {
      setSelectedIndex(filteredItems.length ? filteredItems.length - 1 : -1);
    }
  }, [filteredItems.length, selectedIndex]);

  useEffect(() => {
    itemRefs.current[selectedIndex]?.scrollIntoView({ block: "nearest" });
  }, [selectedIndex]);

  // Escape and focus return are handled by useDialogFocus.
  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (e.nativeEvent.isComposing) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      if (!filteredItems.length) return;
      const step = e.key === "ArrowDown" ? 1 : -1;
      setSelectedIndex((prev) =>
        prev < 0
          ? step > 0
            ? 0
            : filteredItems.length - 1
          : (prev + step + filteredItems.length) % filteredItems.length,
      );
      return;
    }
    if (e.key === "Enter") {
      e.preventDefault();
      const current = filteredItems[selectedIndex];
      if (!current) return;
      if (e.ctrlKey || e.metaKey) {
        current.onAltSelect?.();
      } else {
        current.onSelect();
      }
    }
  };

  if (!isOpen) return null;

  const listId = `${idPrefix}-list`;
  const optionId = (index: number) => `${idPrefix}-option-${index}`;
  const groups: { name: PaletteItem["group"]; entries: number[] }[] = [];
  filteredItems.forEach((item, index) => {
    const last = groups[groups.length - 1];
    if (last && last.name === item.group) last.entries.push(index);
    else groups.push({ name: item.group, entries: [index] });
  });

  return (
    <div
      className="command-palette-backdrop"
      role="presentation"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        ref={dialogRef}
        className="command-palette"
        role="dialog"
        aria-modal="true"
        aria-label="命令面板"
        tabIndex={-1}
      >
        <div className="command-palette-search">
          <Search size={18} aria-hidden="true" />
          <input
            data-autofocus
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={handleKeyDown}
            placeholder="搜索线路、页面或命令"
            aria-label="搜索线路、页面或命令"
            role="combobox"
            aria-expanded="true"
            aria-controls={listId}
            aria-autocomplete="list"
            aria-activedescendant={
              selectedIndex >= 0 && filteredItems.length
                ? optionId(selectedIndex)
                : undefined
            }
            autoComplete="off"
            spellCheck={false}
          />
          <button
            type="button"
            className="command-palette-keycap is-button"
            onClick={onClose}
            aria-label="关闭命令面板"
          >
            ESC 关闭
          </button>
        </div>

        <div className="command-palette-list" id={listId} role="listbox">
          {filteredItems.length === 0 ? (
            <p className="command-palette-empty" role="presentation">
              没有找到“{query.trim()}”相关的线路、页面或命令
            </p>
          ) : (
            groups.map((group) => (
              <div
                key={group.name}
                role="group"
                aria-labelledby={`${idPrefix}-${group.name}`}
              >
                <div
                  className="command-palette-group"
                  id={`${idPrefix}-${group.name}`}
                  role="presentation"
                >
                  {group.name === "命令" ? "快捷命令" : group.name}
                  <span className="command-palette-count" aria-hidden="true">
                    · {group.entries.length}
                  </span>
                </div>
                {group.entries.map((index) => {
                  const item = filteredItems[index];
                  const selected = index === selectedIndex;
                  const Icon = item.icon;
                  return (
                    <div
                      key={item.id}
                      id={optionId(index)}
                      ref={(el) => {
                        itemRefs.current[index] = el;
                      }}
                      role="option"
                      aria-label={
                        item.line
                          ? [
                              item.title,
                              item.subtitle,
                              item.location,
                              item.current && "当前线路",
                            ]
                              .filter(Boolean)
                              .join(" ")
                          : undefined
                      }
                      aria-selected={selected}
                      className="command-palette-item"
                      onClick={() => item.onSelect()}
                      onMouseMove={() => {
                        if (!selected) setSelectedIndex(index);
                      }}
                    >
                      {/* v3：线路不用双字母徽标，用线路图标 + 线路色（与线路表同一身份色）。 */}
                      <span
                        className="command-palette-icon command-palette-glyph"
                        data-kind={
                          item.line
                            ? isOfficialLine(item.line)
                              ? "official"
                              : "line"
                            : "action"
                        }
                        aria-hidden="true"
                      >
                        {item.line ? (
                          isOfficialLine(item.line) ? (
                            <Shield size={16} />
                          ) : (
                            Array.from(lineName(item.line).trim())[0] || "•"
                          )
                        ) : Icon ? (
                          <Icon size={16} />
                        ) : null}
                      </span>
                      <span className="command-palette-text">
                        <span className="command-palette-title">
                          {item.line ? lineName(item.line) : item.title}
                        </span>
                        {item.subtitle && (
                          <span className="command-palette-subtitle">
                            {item.subtitle}
                          </span>
                        )}
                      </span>
                      {item.location && (
                        <span className="command-palette-location">
                          {item.location}
                        </span>
                      )}
                      {item.current && (
                        <span className="command-palette-current">
                          当前线路
                        </span>
                      )}
                      {(selected || item.line) && (
                        <span
                          className="command-palette-hints"
                          aria-hidden="true"
                        >
                          <kbd className="command-palette-keycap">
                            {item.line ? "↵ 切换" : "↵ 执行"}
                          </kbd>
                          {selected && item.onAltSelect && (
                            <kbd className="command-palette-keycap">
                              {isMac() ? "⌘↵ 编辑" : "Ctrl+↵ 编辑"}
                            </kbd>
                          )}
                        </span>
                      )}
                    </div>
                  );
                })}
              </div>
            ))
          )}
        </div>

        <div className="command-palette-footer" aria-hidden="true">
          <span>
            <kbd className="command-palette-keycap">↑ ↓</kbd>选择
          </span>
          <span>
            <kbd className="command-palette-keycap">↵</kbd>执行/切换
          </span>
          {onEditProvider && (
            <span>
              <kbd className="command-palette-keycap">
                {isMac() ? "⌘↵" : "Ctrl+↵"}
              </kbd>
              编辑线路
            </span>
          )}
          <span>
            <kbd className="command-palette-keycap">Esc</kbd>关闭
          </span>
        </div>
      </div>
    </div>
  );
};
