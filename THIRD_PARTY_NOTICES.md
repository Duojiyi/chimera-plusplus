# Third-Party Notices

## Components licensed under AGPL-3.0-only

Chimera++ links three crates from this project's own repository: `chimera-runtime`,
`chimera-platform` and `chimera-domain`, pinned to commit
`bc54c8ae3611deb3a0082ec6c16124bd86120953` of
https://github.com/Duojiyi/chimera-plusplus. Their workspace declares
`AGPL-3.0-only`; the `LICENSE`, `NOTICE` and `THIRD_PARTY_SOURCES.md` files at that
commit state the terms and the provenance of the code.

Because the application links these crates and incorporates pre-existing code adapted from
`BigPizzaV3/CodexPlusPlus` (listed below), a distributed Chimera++ binary — as well as the
adapted files listed below — is provided under the GNU Affero General Public License v3.0
only ([LICENSE-AGPL-3.0](LICENSE-AGPL-3.0)). The complete corresponding source of every
release is published at https://github.com/Duojiyi/chimera-plusplus at the release tag.
Chimera++'s own original code outside these linked AGPL crates and the AGPL-3.0-only
adapted sections listed below remains available under the MIT License ([LICENSE](LICENSE));
MIT code may be combined into an AGPL-3.0 work.

### BigPizzaV3/CodexPlusPlus (AGPL-3.0-only)

Source: https://github.com/BigPizzaV3/CodexPlusPlus

Licensed under the GNU Affero General Public License v3.0 only (`AGPL-3.0-only`). The full
license text is in [LICENSE-AGPL-3.0](LICENSE-AGPL-3.0). Modified pre-existing code blocks
in the following files carry inline attribution comments naming the upstream commits:

- `src-tauri/src/codex_config.rs` (`0295c9f3`)
- `src-tauri/src/codex_history_migration.rs` (`a6c8a7d6`)
- `src-tauri/src/config.rs` (`d0fcf52c`, `7fe01311`)
- `src-tauri/src/proxy/error.rs` (`a318d2fb`)
- `src-tauri/src/proxy/forwarder.rs` (1.10 declared-window 1M beta header, `a95c683b`)
- `src-tauri/src/proxy/http_client.rs` (`78162cbc`)
- `src-tauri/src/proxy/image_generation_rectifier.rs` (`ab233054`)
- `src-tauri/src/proxy/providers/codex_chat_common.rs` (`dbd6b30`)
- `src-tauri/src/proxy/providers/transform_codex_anthropic.rs` (`4b25ee4`, `dbd6b30`)
- `src-tauri/src/proxy/providers/transform_codex_chat.rs` (`dbd6b30`)
- `src-tauri/src/proxy/providers/transform_codex_chat_gemini_schema.rs` (`57205ba2`, `c0514a22`)
- `src-tauri/src/services/model_fetch.rs` (`254467f9`)
- `src-tauri/src/session_manager/delete_backup.rs` (`4a5ad45d`, `5126bfd`)
- `src-tauri/src/session_manager/providers/codex.rs` (`5126bfd`)

This section states the licensing facts of the linked and adapted components. It is not legal advice.

## MIT-licensed components

Chimera++ 2.0 reuses selected components from the following MIT-licensed projects.
The original license terms and copyright notices are retained below.

## CC Switch

Source: https://github.com/farion1231/cc-switch

Copyright (c) 2025 Jason Young

Licensed under the MIT License. The full license text is in [LICENSE](LICENSE).
Chimera++ adapts the Codex OAuth catalog client version (`db54a77510cf`),
Responses-to-Chat empty-message handling (`f7002d1e2853`), and preservation of
tool parameters during proxy filtering (`3c9d7765bb3d`).
The repository Skill path disambiguation (`5a6a69eab65b`) and session-list
loading indicator (`415551575af4`) adapt CC Switch behavior to the Chimera++ UI.
Version 2.9.12 adapts OpenClaw SQLite sessions (`411687cdb2`), Responses
compaction (`56ac21cf1a`, `8b57c574d6`), parallel tool results (`26ade86e84`),
Codex MCP timeouts and runtime-managed servers (`e752202c93`, `dfb84fd597`),
desktop SQLite discovery (`8fb0f4bca9`) and Astra base pricing (`fe60b3a3e4`).
Further adaptations from CC Switch v4.0.61 include model pagination
(`1b6355fa88`), Claude 5.6 adaptive thinking (`da8ed8d18f`), Claude 5.6 and
Mistral 5 pricing (`310b1c6ce4`), namespaced custom tools (`a2ab4f4318`),
Gemini replay matching (`50ebdaba7b`), Responses reasoning content
(`335270b156`), blank model settings (`12c76c1839`), OpenRouter key usage
(`9508d02945`), OpenCode clock correction (`029a67b85f`) and MiniMax Code
advisor usage (`8ef5da9a4a55`).

Adaptations from CC Switch v4.0.62–v4.0.63:

- Claude Desktop 5.6 model catalog IDs (`2540a2e91`) and in-place library
  metadata updates (`8bd49eb5993e`, `src-tauri/src/claude_desktop_config.rs`).
- Native Responses reasoning IDs and turn-level effort changes (`d46474021`,
  `faaabf99e`, `866a655f7`, under `src-tauri/src/proxy/providers/`).
- Gemini endpoint normalization (`a91ff07b9`, `proxy/gemini_url.rs`) and
  stream diagnostics (`6da6f679f`, `7d5eaa6df`, `proxy/response_processor.rs`
  and `proxy/response_processor/gemini.rs` under `src-tauri/src/`).
- New OpenCode Go endpoints and the Kimi For Coding context window
  (`5e9758126`, `db9f65cce`, under `src/config/`); standard model pricing
  (`db7e77036`, `8a859cdef`, `src-tauri/src/database/schema.rs`).

The shared listener address parser in `src-tauri/src/config.rs` was moved
from the existing server implementation (CC Switch `52752710`).

## Codex App Manager

Source: https://github.com/Wangnov/Codex-App-Manager

Copyright (c) 2026 Wangnov

Licensed under the MIT License. The Windows runtime detection and installation engine is
used through pinned source dependencies (v0.5.23 at `61094c697f55`). The full
license text is available from the upstream repository.

## Codex App Mirror

Source: https://github.com/Wangnov/codex-app-mirror

Copyright (c) 2026 Wangnov

Licensed under the MIT License. Chimera++ maintains an independent fork at
https://github.com/Duojiyi/codex-app-mirror for release distribution.

## Codex-X

Source: https://github.com/yynxxxxx/Codex-X

Copyright (c) 2026 yynxxxxx

Licensed under the MIT License. The compare-and-swap file primitives, the Codex login-type
classifier, the account display-metadata validators and the official quota lookup are
adapted from it; adapted files carry an attribution header. The full license text is
available from the upstream repository.

### Codex-X failover model selection (v2.9.13)

The automatic fallback and primary-recovery rules in
`src-tauri/src/proxy/providers/codex.rs`, `src-tauri/src/proxy/provider_router.rs`
and `src-tauri/src/proxy/forwarder.rs` adapt the model-selection behavior in
Codex-X `apps/desktop/src-tauri/src/failover/proxy.rs` at v0.3.38,
`e8003c6f7ee20913261f003550c5f5b81509496c` (MIT, copyright (c) 2026 yynxxxxx;
license below). Queue snapshots, per-model routes and bridge selection use
Chimera++'s own request pipeline.

### Codex-X note validation (v2.8.0)

The trimmed 1,000 Unicode-character notes rule in `src-tauri/src/database/dao/notes.rs`
is adapted from `apps/desktop/src-tauri/src/skills_mcp/mod.rs` at commit
`8f018fddd3ee1a68464e4df8765eb370ede0c76f`.

```text
MIT License

Copyright (c) 2026 yynxxxxx

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

Codex diagnostics provider validation rules in `src-tauri/src/config_health.rs` are
adapted from Codex-X `apps/desktop/src-tauri/src/config_health.rs` at
`8f018fddd3ee1a68464e4df8765eb370ede0c76f`, under the same MIT license above.
The repair engine is not copied; reads use Chimera++ resource limits.

Managed-block bounds validation in `src-tauri/src/managed_prompts.rs` is adapted
from Codex-X `apps/desktop/src-tauri/src/prompts/managed_agents.rs` at the same
`8f018fddd3ee1a68464e4df8765eb370ede0c76f` revision (MIT, license above). Chimera
markers, byte-preserving projection and legacy hash migration are local changes.

### Codex-X 1M context preset (v2.8.0)

The 1M context switch (`src/utils/codexContextWindow.ts`) adapts the preset and the
turn-off rule of `update_codex_context_window_inner` in Codex-X
`apps/desktop/src-tauri/src/context_config.rs` at
`8f018fddd3ee1a68464e4df8765eb370ede0c76f`: a 1,000,000-token window with a
900,000-token auto-compact limit, where turning the switch off only removes
values equal to the preset. It is rewritten as a minimal text edit of the root
keys so comments and key order survive. MIT license reproduced above.

### Codex-X bundled prompt examples (v2.8.0)

The six Markdown files in `src/config/prompt-templates/` are copied verbatim
from Codex-X `examples/` at revision
`8f018fddd3ee1a68464e4df8765eb370ede0c76f`, copyright (c) 2026 yynxxxxx,
under the MIT license reproduced above. `allowlist.json` records their exact
SHA-256 hashes. Only the three software-development and three writing examples
listed there are distributed. No upstream default registry or remote sync source
is included. Attribution stays outside template bodies to avoid injecting it
into model instructions. Templates are displayed disabled until explicitly enabled.
Saving a template creates an editable local copy; updates to bundled examples
never replace saved or active user instructions.

### Bundled fonts (Overpass, Overpass Mono, and Noto Sans SC)

Variable fonts from Google Fonts, distributed under the SIL Open Font License 1.1:

- Overpass (`src/assets/fonts/Overpass-Variable.ttf`, from `https://github.com/google/fonts/blob/main/ofl/overpass/Overpass[wght].ttf`):
  upstream TTF SHA-256 `970717df17a7f9911dee45f60695d05bfa9d745fa0a11fc5c348371fa21f0073`.
  Patched locally so `periodcentered` (`U+00B7 ·`) has GDEF glyph class 1 (base) instead of 3 (mark) and is removed from GPOS lookup 3 MarkCoverage/MarkArray so middle-dot separators retain their advance width (see `src/assets/fonts/README.md` for reproduction steps). The OFL notice names no Reserved Font Name.
  Vendored patched SHA-256: `bd881e331aa3eb5eb5ddd04d2ae2737d3a0f50836e0b46ac5f2f14ac7e798f1d`
- Overpass Mono (`src/assets/fonts/OverpassMono-Variable.ttf`, unmodified from `https://github.com/google/fonts/blob/main/ofl/overpassmono/OverpassMono[wght].ttf`):
  Vendored SHA-256: `49f230e10251608f0ae1a2ce46be768d7b9ddcbe5cdca2e9f6b762fcbce1ae4f`
- Noto Sans SC (`src/assets/fonts/NotoSansSC-Variable.woff2`, converted without subsetting from `NotoSansSC[wght].ttf` at `https://github.com/google/fonts/tree/a85815a42757630ce188fdad368c2dfc444d4773/ofl/notosanssc`, upstream TTF SHA-256 `a3041811a78c361b1de50f953c805e0244951c21c5bd412f7232ef0d899af0da`):
  Vendored WOFF2 SHA-256: `98a076b10699c87dbfe79d5cc0847130d33e3dc1e6b7a319da8fd7463ef4d57b`

Full copyright and license notices are in `src/public/licenses/Overpass-OFL.txt`,
`src/public/licenses/OverpassMono-OFL.txt` and `src/public/licenses/NotoSansSC-OFL.txt`;
Vite copies these to `dist/licenses/` so they accompany the bundled font files. No runtime font CDN is used.

### LobeHub Static SVG Icons (`@lobehub/icons-static-svg`)

Source: https://github.com/lobehub/lobe-icons (`@lobehub/icons-static-svg`)

Copyright (c) 2023 LobeHub

Licensed under the MIT License. Selected provider and model SVG icons in
`src/icons/extracted/` are extracted at build/author time via `scripts/extract-icons.js`.

## claude-swap

Source: https://github.com/realiti4/claude-swap

Licensed under the MIT License. The Claude subscription quota parsing in
`src-tauri/src/services/subscription.rs` and `src-tauri/src/claude_accounts/quota.rs`
is adapted from `src/claude_swap/oauth.py` at commit
`72ccd58` (the exact commit is recorded in the source comments). The full license
text is available from the upstream repository.

## claude-code-account-switcher

Source: https://github.com/Nemo-Illusionist/claude-code-account-switcher

Licensed under the MIT License. The Claude Desktop cache parsing and token choice in
`src-tauri/src/claude_accounts/desktop_auth.rs` are adapted from `src/desktop_auth.rs`
at commit `bb3446ab`. The full license text is available from the upstream repository.

## OpenAI Codex

Source: https://github.com/openai/codex

Licensed under the Apache License, Version 2.0. Chimera++ does not bundle Codex. Small
parts of the thread-deletion and thread-relation logic in
`src-tauri/src/session_manager/providers/codex.rs` and the state database path handling
in `src-tauri/src/codex_state_db.rs` are adapted from `codex-rs/state` and
`codex-rs/thread-store`, including recognition of `session_model_ids` from
state migration `0063` (`ccf9be8cc458`). The adapted code is modified and each
location carries an attribution comment. A copy of the Apache-2.0 license is available at
https://www.apache.org/licenses/LICENSE-2.0.
