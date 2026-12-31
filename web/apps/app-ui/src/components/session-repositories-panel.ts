import { ContextConsumer } from "@lit/context";
import { css, html, LitElement, nothing, type TemplateResult } from "lit";
import { live } from "lit/directives/live.js";

import {
  appServicesContext,
  appStoreContext,
  sessionContext,
} from "../contexts/app-contexts.js";
import {
  ProtocolClientError,
  type ProtocolRemoteRepository,
  type ProtocolSessionRepository,
  type ProtocolWorkspaceRepository,
  type ProtocolWorkspaceSearchResults,
} from "@trouve-ai/protocol/client";
import { readSignal, withSignalTracking } from "@trouve-ai/ui-foundation/reactivity";
import {
  cloneCandidates,
  filterRepositoryRows,
  repositoryRows,
  searchHitLocation,
  type RepositoryRow,
} from "./session-repositories-panel-model.js";

const failureMessage = (error: unknown, fallback: string): string =>
  error instanceof ProtocolClientError && error.message !== "" ? error.message : fallback;

/** Repositories of the workspace directory for one chat: which are attached,
 * attaching and detaching, searching code across all of them, and cloning
 * more (ADR 0059). All state and effects come from trouve-server. */
export class TrouveSessionRepositoriesPanel extends withSignalTracking(LitElement) {
  static override styles = css`
    :host { display: block; height: 100%; min-height: 0; color: var(--trouve-text); font-size: 12px; }
    * { box-sizing: border-box; }
    h2, h3, p { margin: 0; }
    .surface { height: 100%; display: flex; flex-direction: column; gap: 8px; overflow: auto; padding: 10px; }
    .card { display: grid; gap: 8px; padding: 11px; border: 1px solid var(--trouve-card-border); border-radius: var(--trouve-radius); background: var(--trouve-surface); }
    .card > header { display: flex; align-items: center; gap: 8px; }
    .card h3 { flex: 1; min-width: 0; color: var(--trouve-text-hi); font-size: 13px; }
    .note { color: var(--trouve-text-dim); font-size: 11px; line-height: 1.4; }
    .notice { padding: 6px 8px; border: 1px solid var(--trouve-card-border); border-radius: var(--trouve-radius-sm); color: var(--trouve-text-mid); }
    .notice.error { color: var(--trouve-danger, var(--trouve-text-hi)); }
    .discard-prompt { display: grid; gap: 6px; }
    .discard-prompt p { margin: 0; }
    input[type="search"], input[type="text"] { width: 100%; min-height: 28px; padding: 3px 7px; border: 1px solid var(--trouve-border-strong); border-radius: var(--trouve-radius-sm); color: var(--trouve-text); background: var(--trouve-control-bg); font: inherit; }
    button { min-height: 26px; padding: 2px 8px; border: 1px solid var(--trouve-border-strong); border-radius: var(--trouve-radius-sm); color: var(--trouve-text-mid); background: var(--trouve-control-bg); font: inherit; }
    button:not(:disabled) { cursor: pointer; }
    button:hover:not(:disabled) { color: var(--trouve-text-hi); background: var(--trouve-hover-bg); }
    button:focus-visible, input:focus-visible { outline: 2px solid var(--trouve-accent); outline-offset: 1px; }
    form.inline { display: flex; gap: 6px; }
    form.inline input { flex: 1; min-width: 0; }
    ul { list-style: none; margin: 0; padding: 0; display: grid; gap: 6px; }
    li.repository { display: grid; grid-template-columns: minmax(0, 1fr) auto; gap: 4px 8px; padding: 7px 8px; border: 1px solid var(--trouve-card-border); border-radius: var(--trouve-radius-sm); }
    li.repository.attached { border-color: var(--trouve-accent); }
    .repository-copy { min-width: 0; display: grid; gap: 2px; }
    .repository-copy strong { overflow: hidden; color: var(--trouve-text-hi); text-overflow: ellipsis; white-space: nowrap; }
    .repository-copy span { overflow: hidden; color: var(--trouve-text-dim); font-size: 11px; text-overflow: ellipsis; white-space: nowrap; }
    .repository-copy span.index-status { overflow: visible; text-overflow: clip; white-space: normal; }
    .repository-actions { display: flex; align-items: center; gap: 8px; }
    .repository-actions label { display: flex; align-items: center; gap: 4px; color: var(--trouve-text-dim); font-size: 11px; white-space: nowrap; }
    .hit { display: grid; gap: 3px; }
    .hit code { color: var(--trouve-text-mid); font-size: 11px; overflow-wrap: anywhere; }
    .hit pre { max-height: 120px; margin: 0; overflow: auto; padding: 6px; border-radius: var(--trouve-radius-sm); background: var(--trouve-control-bg); color: var(--trouve-text-mid); font-size: 11px; }
    .result-header { display: flex; align-items: center; gap: 8px; }
    .result-header strong { flex: 1; min-width: 0; color: var(--trouve-text-hi); }
    .empty { padding: 14px; color: var(--trouve-text-dim); text-align: center; }
  `;

  readonly #services = new ContextConsumer(this, { context: appServicesContext, subscribe: true });
  readonly #store = new ContextConsumer(this, { context: appStoreContext, subscribe: true });
  readonly #sessionScope = new ContextConsumer(this, { context: sessionContext, subscribe: true });

  #loadedKey = "";
  #loadedSessionId = "";
  #focusedDiscardPrompt: { readonly name: string } | undefined;
  /** Repository whose row takes focus once its controls are enabled again,
   * after the confirmation about it closed. */
  #returnFocusTo = "";
  #loadError = "";
  /** A detach the server refused because it would delete git-ignored files,
   * with the chat it was for: confirming acts on that chat and no other. */
  #discardPrompt:
    | { readonly sessionId: string; readonly name: string; readonly message: string }
    | undefined;
  #repositories: readonly ProtocolWorkspaceRepository[] = [];
  #attached: readonly ProtocolSessionRepository[] = [];
  #loading = false;
  #busy = "";
  #notice = "";
  #noticeIsError = false;
  #filter = "";
  #searchQuery = "";
  #searching = false;
  #searchResults: ProtocolWorkspaceSearchResults | undefined;
  #searchAbort: AbortController | undefined;
  #remote: readonly ProtocolRemoteRepository[] | undefined;
  #generation = 0;

  get #sessionId(): string {
    return this.#sessionScope.value?.sessionId ?? "";
  }

  #session() {
    return this.#store.value?.sessionMetadata(this.#sessionId);
  }

  #workspaceIsDirectory(): boolean {
    const store = this.#store.value;
    const session = this.#session();
    if (store === undefined || session === undefined) return false;
    return readSignal(store.workspaces)
      .find((workspace) => workspace.id === session.workspace_id)?.kind === "directory";
  }

  override disconnectedCallback(): void {
    super.disconnectedCallback();
    this.#searchAbort?.abort();
    this.#generation += 1;
  }

  override updated(): void {
    // A confirmation that just appeared takes focus, on the action that
    // deletes nothing, so it cannot be missed or triggered by accident.
    const prompt = this.#discardPrompt;
    if (prompt !== this.#focusedDiscardPrompt) {
      const closed = this.#focusedDiscardPrompt;
      this.#focusedDiscardPrompt = prompt;
      if (prompt !== undefined) {
        this.renderRoot.querySelector<HTMLButtonElement>("[data-discard-safe]")?.focus();
      } else if (closed !== undefined) {
        // The buttons that held focus are gone with the confirmation; it
        // goes back to the repository the confirmation was about.
        this.#returnFocusTo = closed.name;
      }
    }
    this.#restoreRowFocus();
    // Reload when the chat changes or its attached set changes elsewhere
    // (for example the agent attached a repository during a turn).
    const session = this.#session();
    const key = `${this.#sessionId}|${
      (session?.repositories ?? []).map((repository) => repository.name).join(",")
    }|${this.#workspaceIsDirectory()}`;
    if (key === this.#loadedKey) return;
    this.#loadedKey = key;
    if (this.#sessionId !== this.#loadedSessionId) {
      // Another chat: nothing listed for the previous one applies to it.
      this.#loadedSessionId = this.#sessionId;
      this.#generation += 1;
      this.#repositories = [];
      this.#attached = [];
      this.#searchResults = undefined;
      this.#discardPrompt = undefined;
      this.#focusedDiscardPrompt = undefined;
      this.#returnFocusTo = "";
      this.#loadError = "";
      this.#notice = "";
      this.requestUpdate();
    }
    if (this.#workspaceIsDirectory()) void this.#load();
  }

  async #load(): Promise<void> {
    const services = this.#services.value;
    const session = this.#session();
    if (services === undefined || session === undefined) return;
    const generation = ++this.#generation;
    this.#loading = true;
    this.requestUpdate();
    try {
      const [listed, attached] = await Promise.all([
        services.protocol.workspaceRepositories(session.workspace_id),
        services.protocol.sessionRepositories(session.id),
      ]);
      if (generation !== this.#generation) return;
      this.#repositories = listed.repositories;
      this.#attached = attached;
      this.#loadError = "";
    } catch (error) {
      if (generation !== this.#generation) return;
      // Kept apart from action notices: it clears when a load succeeds.
      this.#loadError = failureMessage(error, "Repositories could not be loaded.");
    } finally {
      if (generation === this.#generation) {
        this.#loading = false;
        this.requestUpdate();
      }
    }
  }

  #setNotice(message: string, isError: boolean): void {
    this.#notice = message;
    this.#noticeIsError = isError;
    this.requestUpdate();
  }

  async #run(busy: string, action: () => Promise<string>, failure: string): Promise<void> {
    if (this.#busy !== "") return;
    this.#busy = busy;
    this.#setNotice("", false);
    try {
      const message = await action();
      this.#setNotice(message, false);
    } catch (error) {
      this.#setNotice(failureMessage(error, failure), true);
    } finally {
      this.#busy = "";
      await this.#load();
    }
  }

  #attach(name: string): Promise<void> {
    const services = this.#services.value;
    const sessionId = this.#sessionId;
    if (services === undefined || sessionId === "") return Promise.resolve();
    return this.#run(`attach:${name}`, async () => {
      const attached = await services.protocol.attachSessionRepository(sessionId, { name });
      return `${attached.name} is attached on ${attached.branch}.`;
    }, `${name} could not be attached.`);
  }

  #restoreRowFocus(): void {
    const name = this.#returnFocusTo;
    // Row controls are disabled while a request or a reload runs.
    if (name === "" || this.#busy !== "" || this.#loading) return;
    this.#returnFocusTo = "";
    [...this.renderRoot.querySelectorAll<HTMLElement>("li[data-repository]")]
      .find((row) => row.dataset.repository === name)
      ?.querySelector<HTMLButtonElement>("button:not([disabled])")
      ?.focus();
  }

  #detach(name: string, discardIgnored = false, forSessionId?: string): Promise<void> {
    const services = this.#services.value;
    const sessionId = forSessionId ?? this.#sessionId;
    // A confirmation only ever applies to the chat that was shown it.
    if (services === undefined || sessionId === "" || sessionId !== this.#sessionId) {
      return Promise.resolve();
    }
    this.#discardPrompt = undefined;
    return this.#run(`detach:${name}`, async () => {
      try {
        await services.protocol.detachSessionRepository(sessionId, name, { discardIgnored });
      } catch (error) {
        // The panel may show another chat by the time this one answers.
        if (sessionId !== this.#sessionId) return "";
        // Ignored files are in no snapshot; deleting them is the user's call.
        if (error instanceof ProtocolClientError && error.code === "discard_required") {
          this.#discardPrompt = { sessionId, name, message: error.message };
          return "";
        }
        throw error;
      }
      if (sessionId !== this.#sessionId) return "";
      return `${name} is detached. Its branch and work are kept and return when you attach it again.`;
    }, `${name} could not be detached.`);
  }

  #setSearchExcluded(name: string, excluded: boolean): Promise<void> {
    const services = this.#services.value;
    const session = this.#session();
    if (services === undefined || session === undefined) return Promise.resolve();
    return this.#run(`exclude:${name}`, async () => {
      await services.protocol.updateWorkspaceRepository(session.workspace_id, name, {
        search_excluded: excluded,
      });
      return excluded
        ? `${name} is excluded from workspace search.`
        : `${name} is included in workspace search.`;
    }, `${name} could not be updated.`);
  }

  #clone(url: string): Promise<void> {
    const services = this.#services.value;
    const session = this.#session();
    const source = url.trim();
    if (services === undefined || session === undefined || source === "") {
      return Promise.resolve();
    }
    return this.#run("clone", async () => {
      const cloned = await services.protocol.cloneWorkspaceRepository(session.workspace_id, {
        url: source,
      });
      this.#remote = undefined;
      return `${cloned.name} was cloned into the workspace directory.`;
    }, "The repository could not be cloned.");
  }

  async #loadRemote(): Promise<void> {
    const services = this.#services.value;
    const session = this.#session();
    if (services === undefined || session === undefined || this.#busy !== "") return;
    this.#busy = "remote";
    this.requestUpdate();
    try {
      this.#remote = cloneCandidates(
        await services.protocol.remoteRepositories(session.workspace_id),
      );
    } catch (error) {
      this.#setNotice(failureMessage(error, "GitHub repositories could not be listed."), true);
    } finally {
      this.#busy = "";
      this.requestUpdate();
    }
  }

  async #search(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    const services = this.#services.value;
    const session = this.#session();
    const query = this.#searchQuery.trim();
    if (services === undefined || session === undefined || query === "") return;
    this.#searchAbort?.abort();
    const abort = new AbortController();
    this.#searchAbort = abort;
    this.#searching = true;
    this.requestUpdate();
    try {
      const results = await services.protocol.searchWorkspace(
        session.workspace_id,
        query,
        abort.signal,
      );
      if (abort.signal.aborted) return;
      this.#searchResults = results;
    } catch (error) {
      if (abort.signal.aborted) return;
      this.#setNotice(failureMessage(error, "The workspace search failed."), true);
    } finally {
      if (!abort.signal.aborted) {
        this.#searching = false;
        this.requestUpdate();
      }
    }
  }

  protected override render(): TemplateResult {
    const store = this.#store.value;
    // Subscribe to session metadata so attachments made elsewhere re-render.
    if (store !== undefined) readSignal(store.sessions);
    if (this.#sessionId === "" || this.#session() === undefined) {
      return html`<div class="surface"><div class="empty">Select a session to see its repositories.</div></div>`;
    }
    if (!this.#workspaceIsDirectory()) {
      return html`<div class="surface"><div class="empty">This session belongs to a single repository. Chats started in the workspace directory can work across several.</div></div>`;
    }
    const rows = filterRepositoryRows(
      repositoryRows(this.#repositories, this.#attached),
      this.#filter,
    );
    return html`
      <div class="surface">
        ${this.#loadError === ""
          ? nothing
          : html`<p class="notice error" role="alert">${this.#loadError}</p>`}
        ${this.#notice === ""
          ? nothing
          : html`<p class=${this.#noticeIsError ? "notice error" : "notice"} role=${this.#noticeIsError ? "alert" : "status"}>${this.#notice}</p>`}
        ${this.#renderDiscardPrompt()}
        <section class="card" aria-labelledby="repositories-title">
          <header>
            <h3 id="repositories-title">Repositories</h3>
            <button type="button" ?disabled=${this.#loading} @click=${() => void this.#load()}>
              ${this.#loading ? "Refreshing…" : "Refresh"}
            </button>
          </header>
          <p class="note">Attached repositories have their own worktree in this chat. Your checkouts are never changed.</p>
          <input
            type="search"
            aria-label="Filter repositories"
            placeholder="Filter by name, remote, or description"
            .value=${this.#filter}
            @input=${(event: Event) => {
              this.#filter = (event.currentTarget as HTMLInputElement).value;
              this.requestUpdate();
            }}
          />
          ${rows.length === 0
            ? html`<div class="empty">${this.#loading ? "Loading repositories…" : "No repositories match."}</div>`
            : html`<ul>${rows.map((row) => this.#renderRepository(row))}</ul>`}
        </section>
        <section class="card" aria-labelledby="repository-search-title">
          <header><h3 id="repository-search-title">Search every repository</h3></header>
          <p class="note">Searches your current checkouts, including uncommitted work, except repositories with Search turned off.</p>
          <form class="inline" role="search" @submit=${(event: SubmitEvent) => void this.#search(event)}>
            <input
              type="search"
              aria-label="Search code across repositories"
              placeholder="What are you looking for?"
              .value=${this.#searchQuery}
              @input=${(event: Event) => {
                this.#searchQuery = (event.currentTarget as HTMLInputElement).value;
              }}
            />
            <button type="submit" ?disabled=${this.#searching}>${this.#searching ? "Searching…" : "Search"}</button>
          </form>
          ${this.#renderSearchResults()}
        </section>
        <section class="card" aria-labelledby="repository-clone-title">
          <header><h3 id="repository-clone-title">Clone a repository</h3></header>
          <p class="note">Adds a new folder to the workspace directory. Accepts an HTTPS or SSH URL, or a GitHub owner/name. HTTPS clones from GitHub use your signed-in account.</p>
          <form class="inline" @submit=${(event: SubmitEvent) => {
            event.preventDefault();
            const input = (event.currentTarget as HTMLFormElement).elements.namedItem("url");
            if (input instanceof HTMLInputElement) void this.#clone(input.value);
          }}>
            <input type="text" name="url" aria-label="Repository URL" autocomplete="off" spellcheck="false" placeholder="owner/name or git@host:owner/name.git" />
            <button type="submit" ?disabled=${this.#busy !== ""}>${this.#busy === "clone" ? "Cloning…" : "Clone"}</button>
          </form>
          ${this.#remote === undefined
            ? html`<button type="button" ?disabled=${this.#busy !== ""} @click=${() => void this.#loadRemote()}>
                ${this.#busy === "remote" ? "Loading…" : "Browse GitHub repositories"}
              </button>`
            : this.#remote.length === 0
              ? html`<div class="empty">Every repository GitHub lists is already cloned.</div>`
              : html`<ul>${this.#remote.map((repository) => html`
                  <li class="repository">
                    <span class="repository-copy">
                      <strong>${repository.name_with_owner}</strong>
                      <span>${repository.description ?? (repository.private ? "Private repository" : "")}</span>
                    </span>
                    <span class="repository-actions">
                      <button type="button" ?disabled=${this.#busy !== ""} @click=${() => void this.#clone(repository.preferred_url)}>Clone</button>
                    </span>
                  </li>`)}</ul>`}
        </section>
      </div>
    `;
  }

  #renderDiscardPrompt(): TemplateResult | typeof nothing {
    const prompt = this.#discardPrompt;
    if (prompt === undefined || prompt.sessionId !== this.#sessionId) return nothing;
    return html`
      <div
        class="notice error discard-prompt"
        role="alertdialog"
        aria-labelledby="discard-prompt-title"
        aria-describedby="discard-prompt-message"
      >
        <strong id="discard-prompt-title">Delete ignored files in ${prompt.name}?</strong>
        <p id="discard-prompt-message">${prompt.message}</p>
        <span class="repository-actions">
          <button
            type="button"
            ?disabled=${this.#busy !== ""}
            @click=${() => void this.#detach(prompt.name, true, prompt.sessionId)}
          >Delete them and detach</button>
          <button
            type="button"
            data-discard-safe
            @click=${() => {
              this.#discardPrompt = undefined;
              this.requestUpdate();
            }}
          >Keep attached</button>
        </span>
      </div>
    `;
  }

  #renderRepository(row: RepositoryRow): TemplateResult {
    // Rows are stale while a load is in flight, so nothing acts on them.
    const busy = this.#busy !== "" || this.#loading;
    return html`
      <li class=${row.attached ? "repository attached" : "repository"} data-repository=${row.name}>
        <span class="repository-copy">
          <strong>${row.name}</strong>
          <span>${row.attached
            ? `Attached on ${row.sessionBranch}`
            : [row.remote, row.branch].filter((part) => part !== "").join(" · ")}</span>
          ${row.description === "" ? nothing : html`<span>${row.description}</span>`}
          <span class="index-status">Search index: ${row.indexSummary}</span>
        </span>
        <span class="repository-actions">
          <label title="Include this repository in workspace search">
            <input
              type="checkbox"
              .checked=${live(!row.searchExcluded)}
              ?disabled=${busy}
              @change=${(event: Event) =>
                void this.#setSearchExcluded(row.name, !(event.currentTarget as HTMLInputElement).checked)}
            />Search
          </label>
          ${row.attached
            ? html`<button type="button" ?disabled=${busy} @click=${() => void this.#detach(row.name)}>
                ${this.#busy === `detach:${row.name}` ? "Detaching…" : "Detach"}
              </button>`
            : html`<button type="button" ?disabled=${busy} @click=${() => void this.#attach(row.name)}>
                ${this.#busy === `attach:${row.name}` ? "Attaching…" : "Attach"}
              </button>`}
        </span>
      </li>
    `;
  }

  #renderSearchResults(): TemplateResult | typeof nothing {
    const results = this.#searchResults;
    if (results === undefined) return nothing;
    const attached = new Set(this.#attached.map((repository) => repository.name));
    if (results.repositories.length === 0) {
      return html`<div class="empty">No matches in ${results.searched.length} repositories.</div>`;
    }
    return html`
      <p class="note">Searched ${results.searched.length} repositories${results.excluded.length === 0 ? "" : `; ${results.excluded.length} excluded`}. Most relevant first.</p>
      <ul>
        ${results.repositories.map((repository) => html`
          <li class="repository">
            <span class="repository-copy">
              <span class="result-header"><strong>${repository.repository}</strong></span>
              ${repository.error == null
                ? repository.hits.map((hit) => html`
                    <span class="hit">
                      <code>${searchHitLocation(hit)}</code>
                      ${hit.content === undefined || hit.content === ""
                        ? nothing
                        : html`<pre>${hit.content}</pre>`}
                    </span>`)
                : html`<span>${repository.error}</span>`}
            </span>
            <span class="repository-actions">
              ${attached.has(repository.repository)
                ? html`<span class="note">Attached</span>`
                : html`<button type="button" ?disabled=${this.#busy !== ""} @click=${() => void this.#attach(repository.repository)}>Attach</button>`}
            </span>
          </li>`)}
      </ul>
    `;
  }
}

if ("customElements" in globalThis && !customElements.get("trouve-session-repositories-panel")) {
  customElements.define("trouve-session-repositories-panel", TrouveSessionRepositoriesPanel);
}

declare global {
  interface HTMLElementTagNameMap {
    "trouve-session-repositories-panel": TrouveSessionRepositoriesPanel;
  }
}
