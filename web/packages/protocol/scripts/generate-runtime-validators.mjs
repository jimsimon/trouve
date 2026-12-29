import {
  asRecord,
  componentArray,
  componentRef,
  generateModule,
  parseGeneratorArguments,
  readJson,
  writeGeneratedModules,
} from "./runtime-validators.mjs";

const packageRoot = new URL("../", import.meta.url);
const { checkOnly } = parseGeneratorArguments();

const protocolSchemaId = "urn:trouve:protocol-openapi";
const protocolDocument = readJson(new URL("src/generated/protocol-openapi.json", packageRoot));
const protocolSchemas = asRecord(asRecord(protocolDocument.components)?.schemas);

// The public OpenAPI uses oneOf so generated clients get a scalar union. AJV's
// standalone oneOf bookkeeping is much larger than the equivalent JSON Schema
// type union, so compile the runtime copy to the compact form while preserving
// exactly the same accepted values.
const modelOptionValue = asRecord(protocolSchemas?.ModelOptionValue);
if (!Array.isArray(modelOptionValue?.oneOf)) {
  throw new TypeError("protocol schema has no ModelOptionValue variants");
}
modelOptionValue.type = ["string", "number", "boolean"];
delete modelOptionValue.oneOf;
delete modelOptionValue.description;

// Full PR detail adds optional check links and timestamps to the compact
// CheckRun projection. The PR workspace validates those fields in its lazy
// handwritten detail guard, and every URL is independently filtered before
// use. Omitting the same optional leaves from the shared AJV validator avoids
// adding roughly 20 KB of generated branches to every app build.
const checkRun = asRecord(protocolSchemas?.CheckRun);
const checkRunProperties = asRecord(checkRun?.properties);
if (checkRunProperties !== undefined) {
  delete checkRunProperties.details_url;
  delete checkRunProperties.started_at;
  delete checkRunProperties.completed_at;
}

// JSON object keys are always strings. utoipa currently describes the keys of
// Rust maps keyed by u64 as integer-valued `propertyNames`, which rejects the
// wire representation (for example `{ "7": "openai/gpt-5.6" }`). Normalize
// those thread-snapshot maps only in the runtime validator until the
// upstream schema generator can express numeric string keys directly.
const threadViewSnapshot = asRecord(protocolSchemas?.ThreadViewSnapshot);
const threadViewProperties = asRecord(threadViewSnapshot?.properties);
for (const name of [
  "turn_models",
  "turn_thinking_levels",
  "turn_steerable",
  "turn_started_at",
  "turn_duration_ms",
]) {
  const property = asRecord(threadViewProperties?.[name]);
  const propertyNames = asRecord(property?.propertyNames);
  if (propertyNames?.type === "integer") {
    property.propertyNames = { type: "string", pattern: "^(0|[1-9][0-9]*)$" };
  }
}

// JSON transport object keys are strings by construction. Drop utoipa's
// unconstrained string-only propertyNames checks from the runtime copy; AJV
// otherwise emits a redundant loop for every map in each validator graph.
const removeRedundantPropertyNames = (value) => {
  if (Array.isArray(value)) {
    for (const item of value) removeRedundantPropertyNames(item);
    return;
  }
  const object = asRecord(value);
  if (object === undefined) return;
  const propertyNames = asRecord(object.propertyNames);
  if (
    propertyNames?.type === "string"
    && Object.keys(propertyNames).length === 1
  ) delete object.propertyNames;
  for (const child of Object.values(object)) removeRedundantPropertyNames(child);
};
removeRedundantPropertyNames(protocolDocument);

const eventEnvelope = asRecord(protocolSchemas?.EventEnvelope);
const eventEnvelopeAllOf = eventEnvelope?.allOf;
const eventEnvelopeFields = Array.isArray(eventEnvelopeAllOf)
  ? eventEnvelopeAllOf.find((candidate) => {
      const schema = asRecord(candidate);
      const properties = asRecord(schema?.properties);
      const required = schema?.required;
      return properties !== undefined
        && Array.isArray(required)
        && ["cursor", "scope", "ts"].every((field) =>
          required.includes(field) && properties[field] !== undefined
        );
    })
  : undefined;
if (eventEnvelopeFields === undefined) {
  throw new TypeError("protocol schema has no EventEnvelope fields");
}

const event = asRecord(protocolSchemas?.Event);
const eventVariants = event?.oneOf;
if (!Array.isArray(eventVariants)) {
  throw new TypeError("protocol schema has no Event variants");
}
const knownEventTypes = [];
for (const variant of eventVariants) {
  const properties = asRecord(asRecord(variant)?.properties);
  const typeSchema = asRecord(properties?.type);
  const values = typeSchema?.enum;
  if (!Array.isArray(values) || values.length !== 1 || typeof values[0] !== "string") {
    throw new TypeError("protocol Event variant has no single string discriminator");
  }
  knownEventTypes.push(values[0]);
}
if (new Set(knownEventTypes).size !== knownEventTypes.length) {
  throw new TypeError("protocol Event has duplicate discriminators");
}

const protocolValidators = {
  session: componentRef(protocolSchemaId, "Session"),
  sessions: componentArray(protocolSchemaId, "Session"),
  forkCheckpointResponse: componentRef(protocolSchemaId, "ForkCheckpointResponse"),
  generatedTitle: componentRef(protocolSchemaId, "GeneratedTitle"),
  summaries: componentRef(protocolSchemaId, "SessionSummariesSnapshot"),
  workspace: componentRef(protocolSchemaId, "WorkspaceListItem"),
  workspaces: componentArray(protocolSchemaId, "WorkspaceListItem"),
  branchList: componentRef(protocolSchemaId, "BranchList"),
  workspaceRepositoryList: componentRef(protocolSchemaId, "WorkspaceRepositoryList"),
  workspaceRepository: componentRef(protocolSchemaId, "WorkspaceRepository"),
  remoteRepositories: componentArray(protocolSchemaId, "RemoteRepository"),
  workspaceSearchResults: componentRef(protocolSchemaId, "WorkspaceSearchResults"),
  sessionRepository: componentRef(protocolSchemaId, "SessionRepository"),
  sessionRepositories: componentArray(protocolSchemaId, "SessionRepository"),
  prInfo: componentRef(protocolSchemaId, "PrInfo"),
  personas: componentArray(protocolSchemaId, "AgentPersona"),
  personaInfos: componentArray(protocolSchemaId, "PersonaInfo"),
  models: componentArray(protocolSchemaId, "ModelInfo"),
  thread: componentRef(protocolSchemaId, "Thread"),
  threads: componentArray(protocolSchemaId, "Thread"),
  threadStatuses: componentArray(protocolSchemaId, "ThreadStatus"),
  queuedPrompts: componentArray(protocolSchemaId, "QueuedPrompt"),
  turnAccepted: componentRef(protocolSchemaId, "TurnAccepted"),
  usageSummary: componentRef(protocolSchemaId, "UsageSummary"),
  dirEntries: componentArray(protocolSchemaId, "DirEntry"),
  paths: { type: "array", items: { type: "string" } },
  fileContent: componentRef(protocolSchemaId, "FileContent"),
  terminalInfo: componentRef(protocolSchemaId, "TerminalInfo"),
  terminalInfos: componentArray(protocolSchemaId, "TerminalInfo"),
  serverInfo: componentRef(protocolSchemaId, "ServerInfo"),
  serverProjection: componentRef(protocolSchemaId, "ServerProjection"),
  providers: componentRef(protocolSchemaId, "ProvidersResponse"),
  provider: componentRef(protocolSchemaId, "ProviderInfo"),
  knownProviders: componentArray(protocolSchemaId, "KnownProvider"),
  loginStarted: componentRef(protocolSchemaId, "LoginStarted"),
  loginStatus: componentRef(protocolSchemaId, "LoginStatus"),
  subscriptions: componentArray(protocolSchemaId, "SubscriptionHealth"),
  localStatus: componentRef(protocolSchemaId, "LocalStatus"),
  localSearch: componentArray(protocolSchemaId, "LocalSearchResult"),
  automation: componentRef(protocolSchemaId, "Automation"),
  automations: componentArray(protocolSchemaId, "Automation"),
  automationTemplates: componentArray(protocolSchemaId, "AutomationTemplate"),
  codeReviewDashboard: componentRef(protocolSchemaId, "CodeReviewDashboard"),
  codeReviewJob: componentRef(protocolSchemaId, "CodeReviewJob"),
  codeReviewSettings: componentRef(protocolSchemaId, "CodeReviewSettings"),
  githubAppStatus: componentRef(protocolSchemaId, "GithubAppStatus"),
  reviewerProfile: componentRef(protocolSchemaId, "ReviewerProfile"),
  codeReviewRepository: componentRef(protocolSchemaId, "CodeReviewRepository"),
  sessionNamingSettings: componentRef(protocolSchemaId, "SessionNamingSettings"),
  githubIntegration: componentRef(protocolSchemaId, "GithubIntegration"),
  mcpServers: componentArray(protocolSchemaId, "McpServerInfo"),
  mcpLogs: componentRef(protocolSchemaId, "McpLogs"),
  cliList: componentRef(protocolSchemaId, "CliList"),
  cliInstallStatus: componentRef(protocolSchemaId, "CliInstallStatus"),
  knownEnvelope: componentRef(protocolSchemaId, "EventEnvelope"),
  compatibleEnvelope: {
    // Unknown additive events need only the stable envelope fields. Supplying
    // the complete OpenAPI component graph here makes AJV emit validators for
    // unrelated request/response models (large PR detail in particular).
    components: {
      schemas: {
        Scope: protocolSchemas?.Scope,
        String: protocolSchemas?.String,
      },
    },
    allOf: [
      {
        type: "object",
        required: ["type"],
        properties: {
          // `not: { const: "" }` is equivalent to the old minLength: 1 rule
          // and lets the standalone ESM stay free of CommonJS runtime helpers.
          type: { type: "string", not: { const: "" } },
        },
      },
      eventEnvelopeFields,
    ],
  },
  // Append new root validators so AJV's generated identifiers for existing
  // exports remain stable and protocol additions produce reviewable diffs.
  modelRoutes: componentArray(protocolSchemaId, "RoutedModelInfo"),
};

const protocolSource = generateModule({
  document: protocolDocument,
  schemaId: protocolSchemaId,
  validatorNamespace: "protocol",
  validators: protocolValidators,
  suffix: `export const knownEventTypes = Object.freeze(${JSON.stringify(
    knownEventTypes,
    null,
    2,
  )});\n`,
});

// Thread snapshots are loaded only when a conversation route opens. Keep the
// comparatively rich folded-item validator in its own lazy bundle so adding
// snapshot validation does not inflate the application entry chunk.
const threadViewSchemaId = "urn:trouve:thread-view-openapi";
const threadViewSource = generateModule({
  document: protocolDocument,
  schemaId: threadViewSchemaId,
  validatorNamespace: "thread-view",
  validators: {
    threadView: componentRef(threadViewSchemaId, "ThreadViewSnapshot"),
  },
});

writeGeneratedModules({
  outputs: [
    ["src/generated/protocol-validators.ts", protocolSource],
    ["src/generated/thread-view-validator.ts", threadViewSource],
  ],
  packageRoot,
  checkOnly,
  regenerateCommand: "npm run generate:validators --workspace @trouve-ai/protocol",
});
