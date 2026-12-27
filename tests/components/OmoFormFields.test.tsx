import { QueryClientProvider } from "@tanstack/react-query";
import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { beforeAll, describe, expect, it, vi } from "vitest";
import { OmoFormFields } from "@/components/providers/forms/OmoFormFields";
import { createTestQueryClient } from "../utils/testQueryClient";

vi.mock("@/components/JsonEditor", () => ({
  default: ({
    value,
    onChange,
  }: {
    value: string;
    onChange: (value: string) => void;
  }) => (
    <textarea
      aria-label="other-fields"
      value={value}
      onChange={(event) => onChange(event.target.value)}
    />
  ),
}));

describe("OmoFormFields (CS-P1-24 OMO Slim infinite re-render regression)", () => {
  it("renders OMO Slim with undefined categories without triggering an infinite re-render loop", () => {
    let renderCount = 0;

    function SlimHarness() {
      renderCount += 1;
      const [agents, setAgents] = useState<
        Record<string, Record<string, unknown>>
      >({
        orchestrator: { model: "anthropic/claude-sonnet-4-6" },
      });
      const [otherFieldsStr, setOtherFieldsStr] = useState("");

      return (
        <OmoFormFields
          modelOptions={[
            {
              value: "anthropic/claude-sonnet-4-6",
              label: "Claude Sonnet 4.6",
            },
          ]}
          agents={agents}
          onAgentsChange={setAgents}
          categories={undefined}
          onCategoriesChange={undefined}
          otherFieldsStr={otherFieldsStr}
          onOtherFieldsStrChange={setOtherFieldsStr}
          isSlim={true}
        />
      );
    }

    const queryClient = createTestQueryClient();
    const { rerender } = render(
      <QueryClientProvider client={queryClient}>
        <SlimHarness />
      </QueryClientProvider>,
    );
    rerender(
      <QueryClientProvider client={queryClient}>
        <SlimHarness />
      </QueryClientProvider>,
    );

    expect(renderCount).toBeLessThan(6);
  });
});

type Rows = Record<string, Record<string, unknown>>;

function renderEditor(initialAgents: Rows = {}) {
  function Editor() {
    const [agents, setAgents] = useState<Rows>(initialAgents);
    const [categories, setCategories] = useState<Rows>({});
    return (
      <>
        <OmoFormFields
          modelOptions={[{ value: "pro/model-a", label: "Model A" }]}
          agents={agents}
          onAgentsChange={setAgents}
          categories={categories}
          onCategoriesChange={setCategories}
          otherFieldsStr=""
          onOtherFieldsStrChange={vi.fn()}
        />
        <output data-testid="profile">
          {JSON.stringify({ agents, categories })}
        </output>
      </>
    );
  }
  const user = userEvent.setup();
  const { container } = render(
    <QueryClientProvider client={createTestQueryClient()}>
      <Editor />
    </QueryClientProvider>,
  );
  return {
    user,
    container,
    profile: () => JSON.parse(screen.getByTestId("profile").textContent!),
  };
}

describe("OMO model sections", () => {
  beforeAll(() => {
    // cmdk scrolls its active option; jsdom has no layout engine.
    if (typeof Element.prototype.scrollIntoView === "function") return;
    Object.defineProperty(Element.prototype, "scrollIntoView", {
      configurable: true,
      value: vi.fn(),
    });
    return () => {
      Reflect.deleteProperty(Element.prototype, "scrollIntoView");
    };
  });

  it("separates add actions from disclosure buttons and preserves focus across toggles", async () => {
    const { user, container } = renderEditor();
    expect(container.querySelector("button button")).toBeNull();
    const toggle = screen.getByRole("button", { name: /^Sub Agents/ });
    const panel = document.getElementById(
      toggle.getAttribute("aria-controls")!,
    );
    expect(panel).toBeVisible();
    await user.click(toggle);
    expect(toggle).toHaveFocus();
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(panel).not.toBeVisible();
    await user.tab();
    const add = screen.getByRole("button", { name: "Custom Agents" });
    expect(add).toHaveFocus();
    await user.tab();
    expect(screen.getByRole("button", { name: /^Categories/ })).toHaveFocus();
    await user.click(add);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByPlaceholderText("agent key")).toBeVisible();
    await user.click(add);
    expect(screen.getAllByPlaceholderText("agent key")).toHaveLength(2);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
  });

  it("does not expose the folded JSON editor and keeps its toggle focused for keyboard use", async () => {
    const { user } = renderEditor();
    const toggle = screen.getByRole("button", { name: /Other Fields/ });
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    await user.click(toggle);
    expect(screen.getByRole("textbox")).toBeVisible();
    await user.keyboard(" ");
    expect(toggle).toHaveFocus();
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
  });

  it.each(["sisyphus", "existing", ""])(
    "prevents a rename to '%s' from replacing or deleting saved settings",
    async (name) => {
      const initial = {
        review: { model: "pro/model-a", temperature: 0.3 },
        existing: { model: "pro/other", variant: "fast" },
      };
      const { user, profile } = renderEditor(initial);
      const field = screen.getByDisplayValue("review");
      await user.clear(field);
      if (name) await user.type(field, name);
      await user.tab();
      expect(profile().agents).toEqual(initial);
      expect(field).toHaveValue("review");
    },
  );

  it("renames a saved row with its advanced editor and does not reuse it after removing the row", async () => {
    const { user, profile } = renderEditor({
      review: { model: "pro/model-a", temperature: 0.3 },
    });
    const field = screen.getByDisplayValue("review");
    const row = within(field.parentElement!);
    await user.click(row.getByRole("button", { name: "Advanced" }));
    const editor = screen.getByDisplayValue(/temperature/);
    await user.clear(field);
    await user.type(field, "revised");
    await user.tab();
    expect(profile().agents).toEqual({
      revised: { model: "pro/model-a", temperature: 0.3 },
    });
    expect(editor).toBeVisible();
    await user.click(row.getByRole("button", { name: "Delete" }));
    expect(profile().agents).toEqual({});
    await user.click(screen.getByRole("button", { name: "Custom Agents" }));
    const next = screen.getByPlaceholderText("agent key");
    const advanced = within(next.parentElement!).getByRole("button", {
      name: "Advanced",
    });
    expect(advanced).toBeDisabled();
    await user.type(next, "review");
    await user.tab();
    expect(advanced).toBeEnabled();
    expect(screen.queryByDisplayValue(/temperature/)).not.toBeInTheDocument();
    await user.click(advanced);
    expect(screen.getByPlaceholderText(/temperature/)).toHaveValue("");
  });

  it("keeps a model-first draft out of the profile until named, then removes only the requested row", async () => {
    const initial = { existing: { model: "pro/other", variant: "fast" } };
    const { user, profile } = renderEditor(initial);
    await user.click(screen.getByRole("button", { name: "Custom Agents" }));
    const field = screen.getAllByPlaceholderText("agent key")[1];
    const row = within(field.parentElement!);
    await user.click(row.getByRole("combobox"));
    await user.click(await screen.findByRole("option", { name: "Model A" }));
    expect(profile().agents).toEqual(initial);
    await user.type(field, " review ");
    await user.tab();
    expect(field).toHaveValue("review");
    expect(profile().agents).toEqual({
      ...initial,
      review: { model: "pro/model-a" },
    });
    await user.click(row.getByRole("button", { name: "Delete" }));
    expect(profile().agents).toEqual(initial);
    expect(field).not.toBeInTheDocument();
  });

  it.each(["agent", "category"])(
    "retains a new %s key when tabbing to the model; incomplete rows stay out of the profile",
    async (scope) => {
      const { user, profile } = renderEditor();
      const add = screen.getByRole("button", {
        name: scope === "agent" ? "Custom Agents" : "Custom Categories",
      });
      await user.click(add);
      const key = screen.getByPlaceholderText(scope + " key");
      await user.type(key, "review");
      await user.tab();
      expect(key).toBeInTheDocument();
      expect(key).toHaveValue("review");
      expect(document.activeElement).toHaveAttribute("role", "combobox");
      expect(profile()).toEqual({ agents: {}, categories: {} });
      await user.click(add);
      const second = screen.getAllByPlaceholderText(scope + " key")[1];
      await user.type(second, "draft");
      await user.tab();
      const combo = within(key.parentElement!).getByRole("combobox");
      await user.click(combo);
      await user.click(await screen.findByRole("option", { name: "Model A" }));
      expect(profile()).toEqual({
        agents: {},
        categories: {},
        [scope === "agent" ? "agents" : "categories"]: {
          review: { model: "pro/model-a" },
        },
      });
      expect(second).toHaveValue("draft");
      expect(second).toBeInTheDocument();
    },
  );
});
