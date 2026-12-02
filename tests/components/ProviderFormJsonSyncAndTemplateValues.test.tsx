import { StrictMode } from "react";
import { EditorView } from "codemirror";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { beforeAll, describe, expect, it, vi } from "vitest";
import { ProviderForm } from "@/components/providers/forms/ProviderForm";
import { useTemplateValues } from "@/components/providers/forms/hooks/useTemplateValues";
import type { ProviderPreset } from "@/config/claudeProviderPresets";

const mockFetchModelsForConfig = vi.fn().mockResolvedValue([]);

vi.mock("@/lib/api/model-fetch", async (importOriginal) => {
  const actual =
    await importOriginal<typeof import("@/lib/api/model-fetch")>();
  return {
    ...actual,
    fetchModelsForConfig: (...args: unknown[]) =>
      mockFetchModelsForConfig(...args),
  };
});

vi.mock("@/lib/query/queries", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/lib/query/queries")>();
  return {
    ...actual,
    useSettingsQuery: () => ({
      data: { commonConfigConfirmed: true },
      isLoading: false,
    }),
  };
});

vi.mock("@/components/providers/forms/hooks/useCopilotAuth", () => ({
  useCopilotAuth: () => ({ isAuthenticated: false, accounts: [] }),
}));

vi.mock("@/components/providers/forms/hooks/useCodexOauth", () => ({
  useCodexOauth: () => ({ isAuthenticated: false, accounts: [] }),
}));

vi.mock("@/components/providers/forms/hooks/useXaiOauth", () => ({
  useXaiOauth: () => ({ isAuthenticated: false, accounts: [] }),
}));

beforeAll(() => {
  if (typeof Range !== "undefined" && !Range.prototype.getClientRects) {
    Range.prototype.getClientRects = () =>
      ({
        length: 0,
        item: () => null,
        [Symbol.iterator]: function* () {},
      }) as unknown as DOMRectList;
  }
  if (typeof Range !== "undefined" && !Range.prototype.getBoundingClientRect) {
    Range.prototype.getBoundingClientRect = () =>
      ({
        top: 0,
        left: 0,
        bottom: 0,
        right: 0,
        width: 0,
        height: 0,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      }) as DOMRect;
  }
});

describe("useTemplateValues purity (R1B-16)", () => {
  it("calls onConfigChange once outside React state updater even under StrictMode", () => {
    const onConfigChange = vi.fn();
    let latestConfig = JSON.stringify(
      {
        env: {
          ANTHROPIC_BASE_URL: "https://${REGION}.example.com/${PROJECT}",
          KEEP_ME: "yes",
        },
      },
      null,
      2,
    );

    const preset: ProviderPreset = {
      name: "Templated",
      websiteUrl: "https://example.com",
      settingsConfig: {
        env: {
          ANTHROPIC_BASE_URL: "https://${REGION}.example.com/${PROJECT}",
        },
      },
      templateValues: {
        REGION: {
          label: "Region",
          placeholder: "us",
          defaultValue: "us",
          editorValue: "",
        },
        PROJECT: {
          label: "Project",
          placeholder: "alpha",
          defaultValue: "alpha",
          editorValue: "",
        },
      },
    };

    function Harness() {
      const { handleTemplateValueChange } = useTemplateValues({
        selectedPresetId: "claude-0",
        presetEntries: [{ id: "claude-0", preset }],
        settingsConfig: latestConfig,
        getSettingsConfig: () => latestConfig,
        onConfigChange: (next) => {
          latestConfig = next;
          onConfigChange(next);
        },
      });

      return (
        <div>
          <button
            type="button"
            onClick={() => handleTemplateValueChange("REGION", "eu")}
          >
            set-region
          </button>
          <button
            type="button"
            onClick={() => {
              handleTemplateValueChange("REGION", "ap");
              handleTemplateValueChange("PROJECT", "beta");
            }}
          >
            set-both
          </button>
        </div>
      );
    }

    render(
      <StrictMode>
        <Harness />
      </StrictMode>,
    );

    fireEvent.click(screen.getByText("set-region"));
    // Under StrictMode, functional setState updaters are invoked twice; invoking
    // onConfigChange in the event handler body guarantees exactly one callback.
    expect(onConfigChange).toHaveBeenCalledTimes(1);
    expect(JSON.parse(latestConfig).env.ANTHROPIC_BASE_URL).toBe(
      "https://eu.example.com/alpha",
    );
    expect(JSON.parse(latestConfig).env.KEEP_ME).toBe("yes");

    onConfigChange.mockClear();
    fireEvent.click(screen.getByText("set-both"));
    expect(onConfigChange).toHaveBeenCalledTimes(2);
    expect(JSON.parse(latestConfig).env.ANTHROPIC_BASE_URL).toBe(
      "https://ap.example.com/beta",
    );
  });
});

describe("ProviderForm JSON editor sync and OMO readOnly preview (R1B-13, R1B-16)", () => {
  const renderWithQuery = (ui: React.ReactElement) => {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    return render(
      <QueryClientProvider client={queryClient}>{ui}</QueryClientProvider>,
    );
  };

  it("syncs Claude Base URL, API Key, Model inputs and Fetch Models immediately after JSON editor edits", async () => {
    mockFetchModelsForConfig.mockClear();

    renderWithQuery(
      <ProviderForm
        appId="claude"
        submitLabel="保存"
        onSubmit={vi.fn()}
        onCancel={vi.fn()}
        initialData={{
          name: "Claude Line",
          category: "custom",
          settingsConfig: {
            env: {
              ANTHROPIC_BASE_URL: "https://old.example.com",
              ANTHROPIC_AUTH_TOKEN: "sk-old-token",
              ANTHROPIC_MODEL: "claude-sonnet-4-5",
            },
          },
        }}
      />,
    );

    const editorEl = await waitFor(() => {
      const el = document.querySelector(".cm-editor") as HTMLElement | null;
      expect(el).toBeTruthy();
      return el!;
    });
    const view = EditorView.findFromDOM(editorEl);
    expect(view).toBeTruthy();

    const editedJson = JSON.stringify(
      {
        env: {
          ANTHROPIC_BASE_URL: "https://edited-in-json.example.com",
          ANTHROPIC_AUTH_TOKEN: "sk-edited-in-json",
          ANTHROPIC_MODEL: "claude-opus-4-6",
        },
      },
      null,
      2,
    );

    act(() => {
      view!.dispatch({
        changes: { from: 0, to: view!.state.doc.length, insert: editedJson },
      });
    });

    await waitFor(() => {
      expect(
        screen.getByDisplayValue("https://edited-in-json.example.com"),
      ).toBeInTheDocument();
      expect(
        screen.getByDisplayValue("sk-edited-in-json"),
      ).toBeInTheDocument();
      expect(
        screen.getAllByDisplayValue("claude-opus-4-6").length,
      ).toBeGreaterThan(0);
    });

    fireEvent.click(
      screen.getByRole("button", { name: "providerForm.fetchModels" }),
    );

    await waitFor(() =>
      expect(mockFetchModelsForConfig).toHaveBeenCalledWith(
        "https://edited-in-json.example.com",
        "sk-edited-in-json",
        false,
        undefined,
        "",
        "",
      ),
    );
  });

  it("renders OMO JSON preview as readOnly without a Format button", async () => {
    renderWithQuery(
      <ProviderForm
        appId="opencode"
        submitLabel="保存"
        onSubmit={vi.fn()}
        onCancel={vi.fn()}
        initialData={{
          name: "OMO Config",
          category: "omo",
          settingsConfig: {},
        }}
      />,
    );

    await waitFor(() =>
      expect(document.querySelector(".cm-content")).toBeTruthy(),
    );

    expect(document.querySelector(".cm-content")).toHaveAttribute(
      "contenteditable",
      "false",
    );
    expect(
      screen.queryByRole("button", { name: "格式化" }),
    ).not.toBeInTheDocument();
  });
});
