import { QueryClientProvider } from "@tanstack/react-query";
import { render } from "@testing-library/react";
import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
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
