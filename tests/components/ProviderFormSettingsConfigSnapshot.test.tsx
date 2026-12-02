// Adapted from farion1231/cc-switch 3817c2b2 (MIT)
import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { useCallback } from "react";
import { useForm } from "react-hook-form";
import {
  useApiKeyState,
  useBaseUrlState,
  useModelState,
} from "@/components/providers/forms/hooks";

/**
 * Mirrors ProviderForm's settingsConfig wiring where form.setValue writes without
 * subscribing the render snapshot, proving that useBaseUrlState, useModelState,
 * and useApiKeyState read live form state via getSettingsConfig/getConfig instead
 * of overwriting concurrent JSON editor writes with a stale render snapshot.
 */
const INITIAL_CONFIG = JSON.stringify(
  { env: { ANTHROPIC_BASE_URL: "https://api.old.example" } },
  null,
  2,
);

const CONFIG_FROM_JSON_EDITOR = JSON.stringify(
  {
    env: {
      ANTHROPIC_BASE_URL: "https://api.old.example",
      ANTHROPIC_AUTH_TOKEN: "token-typed-in-json-editor",
      CUSTOM_HEADER_FLAG: "keep-me",
    },
  },
  null,
  2,
);

function Harness({ onReadConfig }: { onReadConfig: (config: string) => void }) {
  const form = useForm<{ settingsConfig: string }>({
    defaultValues: { settingsConfig: INITIAL_CONFIG },
    mode: "onSubmit",
  });

  const handleSettingsConfigChange = useCallback(
    (config: string) => {
      if (form.getValues("settingsConfig") === config) {
        return;
      }
      form.setValue("settingsConfig", config);
    },
    [form],
  );

  const getSettingsConfig = useCallback(
    () => form.getValues("settingsConfig"),
    [form],
  );

  const { handleClaudeBaseUrlChange } = useBaseUrlState({
    appType: "claude",
    category: "custom",
    settingsConfig: form.getValues("settingsConfig"),
    codexConfig: "",
    onSettingsConfigChange: handleSettingsConfigChange,
    onCodexConfigChange: () => {},
    getSettingsConfig,
  });

  const { handleModelChange } = useModelState({
    settingsConfig: form.getValues("settingsConfig"),
    onConfigChange: handleSettingsConfigChange,
    getSettingsConfig,
  });

  const { handleApiKeyChange } = useApiKeyState({
    initialConfig: form.getValues("settingsConfig"),
    onConfigChange: handleSettingsConfigChange,
    getConfig: getSettingsConfig,
    selectedPresetId: null,
    category: "custom",
    appType: "claude",
    apiKeyField: "ANTHROPIC_AUTH_TOKEN",
  });

  return (
    <div>
      <button
        type="button"
        onClick={() => handleSettingsConfigChange(CONFIG_FROM_JSON_EDITOR)}
      >
        edit-json
      </button>
      <button
        type="button"
        onClick={() => handleClaudeBaseUrlChange("https://api.new.example")}
      >
        edit-base-url
      </button>
      <button
        type="button"
        onClick={() =>
          handleModelChange("ANTHROPIC_MODEL", "claude-sonnet-4-6")
        }
      >
        edit-model
      </button>
      <button
        type="button"
        onClick={() => handleApiKeyChange("sk-updated-key")}
      >
        edit-api-key
      </button>
      <button type="button" onClick={() => onReadConfig(getSettingsConfig())}>
        read
      </button>
    </div>
  );
}

let lastRead = "{}";
const renderHarness = () =>
  render(<Harness onReadConfig={(config) => (lastRead = config)} />);
const readConfig = () => {
  fireEvent.click(screen.getByText("read"));
  return JSON.parse(lastRead) as { env?: Record<string, string> };
};

describe("ProviderForm settingsConfig writes preserve prior concurrent edits", () => {
  it("editing base URL after JSON editor preserves JSON editor fields", () => {
    renderHarness();

    fireEvent.click(screen.getByText("edit-json"));
    expect(readConfig().env?.ANTHROPIC_AUTH_TOKEN).toBe(
      "token-typed-in-json-editor",
    );

    fireEvent.click(screen.getByText("edit-base-url"));

    const config = readConfig();
    expect(config.env?.ANTHROPIC_BASE_URL).toBe("https://api.new.example");
    expect(config.env?.ANTHROPIC_AUTH_TOKEN).toBe("token-typed-in-json-editor");
    expect(config.env?.CUSTOM_HEADER_FLAG).toBe("keep-me");
  });

  it("editing model and API key after JSON editor preserves concurrent edits without stale snapshots", () => {
    renderHarness();

    fireEvent.click(screen.getByText("edit-json"));
    fireEvent.click(screen.getByText("edit-model"));
    fireEvent.click(screen.getByText("edit-base-url"));
    fireEvent.click(screen.getByText("edit-api-key"));

    const config = readConfig();
    expect(config.env?.ANTHROPIC_MODEL).toBe("claude-sonnet-4-6");
    expect(config.env?.ANTHROPIC_BASE_URL).toBe("https://api.new.example");
    expect(config.env?.ANTHROPIC_AUTH_TOKEN).toBe("sk-updated-key");
    expect(config.env?.CUSTOM_HEADER_FLAG).toBe("keep-me");
  });
});
