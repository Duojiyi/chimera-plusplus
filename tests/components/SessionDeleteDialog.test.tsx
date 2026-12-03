import { render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import {
  SessionDeleteDialog,
  type SessionDeleteTarget,
} from "@/components/sessions/SessionDeleteDialog";

const target = (
  providerId: string,
  sessionId: string,
): SessionDeleteTarget => ({
  session: {
    providerId,
    sessionId,
    title: `${providerId}-${sessionId}`,
    sourcePath: `/mock/${providerId}/${sessionId}.jsonl`,
  },
});

describe("SessionDeleteDialog backup warnings (R2B-05)", () => {
  it("lists every distinct unbacked-up provider label instead of hardcoding OpenCode", () => {
    render(
      <SessionDeleteDialog
        targets={[
          target("codex", "c1"),
          target("kimi", "k1"),
          target("pi", "p1"),
          target("kimi", "k2"),
        ]}
        onConfirm={vi.fn()}
        onCancel={vi.fn()}
      />,
    );

    expect(
      screen.getByText(
        "以下本地会话记录将被删除。Kimi Code、Pi 会话删除后无法恢复，其余会话删除前会自动备份，可在「已删除的会话」里恢复。",
      ),
    ).toBeInTheDocument();
    expect(screen.queryByText(/OpenCode/)).not.toBeInTheDocument();
  });

  it("names openclaw, hermes, omp, and agy accurately when mixed with backed-up sessions", () => {
    render(
      <SessionDeleteDialog
        targets={[
          target("claude", "cl1"),
          target("openclaw", "oc1"),
          target("hermes", "h1"),
          target("omp", "o1"),
          target("agy", "a1"),
        ]}
        onConfirm={vi.fn()}
        onCancel={vi.fn()}
      />,
    );

    expect(
      screen.getByText(
        "以下本地会话记录将被删除。OpenClaw、Hermes、Oh My Pi、Antigravity 会话删除后无法恢复，其余会话删除前会自动备份，可在「已删除的会话」里恢复。",
      ),
    ).toBeInTheDocument();
  });

  it("promises automatic backup when every selected session is from a backed-up provider", () => {
    render(
      <SessionDeleteDialog
        targets={[target("codex", "c1"), target("gemini", "g1")]}
        onConfirm={vi.fn()}
        onCancel={vi.fn()}
      />,
    );

    expect(
      screen.getByText(
        "以下本地会话记录将被删除。删除前会自动备份，可在「已删除的会话」里恢复。",
      ),
    ).toBeInTheDocument();
  });

  it("warns about permanent deletion when none of the selected sessions are backed up", () => {
    render(
      <SessionDeleteDialog
        targets={[target("kimi", "k1"), target("pi", "p1")]}
        onConfirm={vi.fn()}
        onCancel={vi.fn()}
      />,
    );

    expect(
      screen.getByText("以下本地会话记录将被永久删除，删除后无法恢复。"),
    ).toBeInTheDocument();
  });
});
