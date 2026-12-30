import { readdirSync, readFileSync, statSync } from "node:fs";
import { basename, resolve } from "node:path";

const mode = process.argv[2];
if (mode !== "desktop" && mode !== "pwa") {
  throw new Error("usage: node scripts/check-bundle-budget.mjs <desktop|pwa>");
}

const root = resolve("dist", mode);
const assets = resolve(root, "assets");
const files = readdirSync(assets).map((name) => ({
  name,
  bytes: statSync(resolve(assets, name)).size,
}));
// The Mermaid diagram engine is a single on-demand chunk (named by
// `advancedChunks` in vite.config.ts) that is only fetched when a response
// contains a `mermaid` fence. It carries ELK's compiled layout engine, so it
// is budgeted on its own rather than folded into the always-reachable graph.
const diagramEngine = files.find(({ name }) =>
  name.startsWith("diagram-engine-") && name.endsWith(".js"));
const javascript = files.filter(({ name }) =>
  name.endsWith(".js") && name !== diagramEngine?.name);
const styles = files.filter(({ name }) => name.endsWith(".css"));
const fonts = files.filter(({ name }) => name.endsWith(".woff2"));
const index = readFileSync(resolve(root, "index.html"), "utf8");
const entryName = /assets\/(app-[A-Za-z0-9_-]+\.js)/u.exec(index)?.[1];
const entry = javascript.find(({ name }) => name === entryName);
const worker = javascript.find(({ name }) => name.startsWith("content-worker-"));

// Desktop retains the native-capability adapter in its entry chunk. Keep its
// allowance explicit and narrowly above the durable compaction, chat-
// presentation preference, and Font Awesome icon UI; the PWA remains on the
// original entry ceiling. Font assets have their own explicit budget below.
const entryLimit = mode === "desktop" ? 856_000 : 850_000;
// The locked Vite/Rolldown graph emits 3,254,430 B with provider-admission
// telemetry, two-tier finding-gate labels, background-turn labeling, evidence-backed
// review-history, churn-metrics, implementation-analyst configuration,
// durable turn-phase, conditional-title, route-scoped new-session lifecycle,
// outside-diff review, version-check, per-thread transcript-search, detailed
// agent-activity, attachment-gallery, external-video, managed-agent runtime
// status, and PR-wide
// review-state and workspace-organization additions, including lazy previews,
// mobile playback notices, the route-scoped subscription/API/local usage
// panel with its generated per-model usage schema and scope breakdowns, and
// the scope-verdict causal-waypoint evidence schema and schema-driven model-
// option editors, exact model-option number preservation (including the
// WebKit fallback), and the dedicated background-activity event. The combined
// graphs emit 3,280,024 B for desktop and 3,265,169 B for PWA after combining
// the durable PR-mention event with identity-aware reasoning lifecycle schemas.
// Durable assistant-artifact events and folded attachment items bring the
// combined graphs to 3,287,832 B for desktop and 3,272,977 B for PWA. The
// advisory finding status, re-anchored line evidence, and the managed-agent
// runtime status bring the combined protocol 8.3 graphs to 3,294,114 B and
// 3,279,260 B. The collapsible usage footer with its persisted state and
// collapsed summary brings them to 3,296,049 B and 3,281,194 B. The
// protocol 9.2 review-thread collapse state and Contents-permission health
// schemas bring them to 3,302,298 B and 3,287,443 B. Local naming admission
// status, bounded pending jobs, context-menu copy actions, and provider model-
// catalog invalidation plus the race-safe client timeout envelope bring the
// combined graphs to approximately 3,304,156 B and 3,289,301 B. The protocol
// 9.3 per-role code-review `model_options` schemas on repositories, reviewer
// overrides, and job snapshots bring them to 3,314,468 B and 3,299,613 B.
// The inline Mermaid diagram element and its lazy-loading shim bring them to
// 3,317,073 B and 3,302,236 B (the engine itself is budgeted separately).
// The native web-search presentation brings them to 3,317,539 B and
// 3,302,689 B. Segment-level turn virtualization with its pure agent-body
// span planner and the memoized chat-derived state bring them to 3,322,799 B
// and 3,307,948 B. The protocol 9.5 `carried_verdict` schema on code-review
// findings brings them to 3,325,722 B and 3,310,871 B; preserve less than
// 2 kB of headroom for each. Protocol 9.6's automatic/concrete route catalog,
// provider-priority settings, route-selection and provider-order events, and
// generated validators bring the combined graphs to approximately 3,346 kB
// and 3,331 kB. Protocol 9.7's sticky thread `route` schema and the usage
// panel's route attribution for automatic models bring them to 3,352,650 B
// and 3,337,805 B. The protocol 9.8 model-catalog availability state
// (ServerInfo field, the server.model_catalog_changed event, and the
// downloading placeholders) brings them to 3,356,390 B and 3,341,545 B.
// Moving the protocol client, design tokens, content rendering, and
// transcript into shared workspace packages, the transcript's dedicated
// completion announcer, and hiding title-only reasoning nodes bring them to
// 3,358,466 B and 3,343,621 B. Retrying session naming once and surfacing
// naming failures bring them to 3,359,622 B and 3,344,777 B. Removing the
// embedded Review operations view brings them to 3,294,306 B and
// 3,279,461 B. The protocol 9.9 `supports_steering` field on
// `model.route_selected` and its generated validator bring them to
// 3,295,013 B and 3,280,168 B. The protocol 9.10 persona
// `default_model_options` schemas (AgentPersona and UpsertPersonaRequest
// validators) and the persona settings panel preserving them bring them to
// 3,296,673 B and 3,281,828 B. Protocol 9.11 to 9.13 for the workspace
// directory and multi-repository chats (ADR 0059) add the repository,
// workspace-search, remote-repository, and session-repository schemas with
// their generated validators, the lazily loaded Repos inspection tab, the
// workspace-directory navigation layout, repository-aware pull-request
// selection, and the Details pane's repository list, bringing them to
// 3,364,390 B and 3,349,537 B. Protocol 9.14's detach option, the Repos
// tab's discard prompt and per-chat reset, and pull-request reconciliation by
// repository bring them to 3,366,591 B and 3,351,744 B. Protocol 9.15's
// `local_repository`, selecting and listing pull requests by it, and the
// discard prompt's binding to its chat bring them to 3,368,620 B and
// 3,353,773 B. Preserve less
// than 2 kB of headroom for each. Entry, worker, and largest-chunk budgets
// below still prevent one bundle from hiding in the aggregate.
const totalJavaScriptLimit = mode === "desktop" ? 3_370_000 : 3_355_000;
// beautiful-mermaid 1.1 with elk.bundled emits 1,524,273 B (469 kB gzipped).
// Preserve less than 6 kB of headroom.
const diagramEngineLimit = 1_530_000;
// Version-check, transcript-search, compact navigation, and the sticky
// multi-mode usage panel with thread/session model rows plus workspace
// organization styling bring the clean artifact to 190,958 B. The pinned
// sidebar chrome, sticky workspace headers, and collapsible usage footer
// bring it to 193,215 B. The continuation rules for turns mounted as several
// virtual rows bring it to 194,961 B. The single-line inspection tab strip
// that fits a sixth tab and the workspace-directory new-chat states bring it
// to 195,671 B. Preserve less than 2 kB of headroom.
const totalStyleLimit = 197_500;
const limits = {
  entry: entryLimit,
  worker: 350_000,
  javascript: totalJavaScriptLimit,
  styles: totalStyleLimit,
  fonts: 125_000,
  largestChunk: entryLimit,
  diagramEngine: diagramEngineLimit,
};
const total = (entries) => entries.reduce((bytes, entry) => bytes + entry.bytes, 0);
const fail = (message) => {
  throw new Error(`${mode} bundle budget exceeded: ${message}`);
};

if (entry === undefined) fail("the hashed application entry could not be identified");
if (entry.bytes > limits.entry) fail(`${entry.name} is ${entry.bytes} bytes (limit ${limits.entry})`);
if (worker === undefined) fail("the lazy content worker is missing");
if (worker.bytes > limits.worker) fail(`${worker.name} is ${worker.bytes} bytes (limit ${limits.worker})`);
if (diagramEngine === undefined) fail("the lazy diagram engine chunk is missing");
if (diagramEngine.bytes > limits.diagramEngine) {
  fail(`${diagramEngine.name} is ${diagramEngine.bytes} bytes (limit ${limits.diagramEngine})`);
}
const largest = javascript.reduce((current, entry) =>
  entry.bytes > current.bytes ? entry : current, { name: "", bytes: 0 });
if (largest.bytes > limits.largestChunk) {
  fail(`${largest.name} is ${largest.bytes} bytes (chunk limit ${limits.largestChunk})`);
}
if (total(javascript) > limits.javascript) {
  fail(`JavaScript totals ${total(javascript)} bytes (limit ${limits.javascript})`);
}
if (total(styles) > limits.styles) {
  fail(`CSS totals ${total(styles)} bytes (limit ${limits.styles})`);
}
if (total(fonts) > limits.fonts) {
  fail(`font assets total ${total(fonts)} bytes (limit ${limits.fonts})`);
}

console.log(
  `${mode} bundle within budget: entry ${basename(entry.name)} ${entry.bytes} B, `
  + `worker ${worker.bytes} B, JS ${total(javascript)} B, CSS ${total(styles)} B, `
  + `fonts ${total(fonts)} B, lazy diagram engine ${diagramEngine.bytes} B`,
);
