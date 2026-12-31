import { readFileSync } from "node:fs";

import { describe, expect, it } from "vitest";

import {
  cloneCandidates,
  filterRepositoryRows,
  repositoryIndexSummary,
  repositoryRows,
  searchHitLocation,
} from "./session-repositories-panel-model.js";

const repository = (name: string, extra: Record<string, unknown> = {}) => ({
  name,
  path: `/home/me/git/${name}`,
  search_excluded: false,
  ...extra,
});

describe("session repositories panel model", () => {
  it("lists attached repositories first with the chat's branch", () => {
    const rows = repositoryRows(
      [
        repository("alpha", { remote: { host: "github.com", owner: "acme", name: "alpha" } }),
        repository("site.io", { current_branch: "main", description: "Family site" }),
        repository("beta", { search_excluded: true, description: "Beta" }),
      ],
      [{
        name: "site.io",
        repository_path: "/home/me/git/site.io",
        worktree_path: "/data/worktrees/se_1/site.io",
        branch: "trouve/abc123",
        base_ref: "main",
      }],
    );
    expect(rows.map((row) => row.name)).toEqual(["site.io", "alpha", "beta"]);
    expect(rows[0]).toMatchObject({
      attached: true,
      sessionBranch: "trouve/abc123",
      branch: "main",
      description: "Family site",
    });
    expect(rows[1]).toMatchObject({ attached: false, remote: "acme/alpha" });
    expect(rows[2]?.searchExcluded).toBe(true);
    expect(rows[2]?.description).toBe("");
  });

  it("filters on name, remote, and description", () => {
    const rows = repositoryRows(
      [
        repository("alpha", { remote: { host: "github.com", owner: "acme", name: "widgets" } }),
        repository("site.io", { description: "Family site" }),
      ],
      [],
    );
    expect(filterRepositoryRows(rows, "  ")).toHaveLength(2);
    expect(filterRepositoryRows(rows, "WIDGETS").map((row) => row.name)).toEqual(["alpha"]);
    expect(filterRepositoryRows(rows, "family site").map((row) => row.name)).toEqual(["site.io"]);
    expect(filterRepositoryRows(rows, "family widgets")).toHaveLength(0);
  });

  it("offers only repositories that are not cloned yet", () => {
    const remote = (name: string, local?: string) => ({
      host: "github.com",
      name_with_owner: `acme/${name}`,
      private: false,
      clone_url: `https://github.com/acme/${name}.git`,
      ssh_url: `git@github.com:acme/${name}.git`,
      preferred_url: `git@github.com:acme/${name}.git`,
      ...(local === undefined ? {} : { local_name: local }),
    });
    expect(
      cloneCandidates([remote("alpha", "alpha"), remote("site.io")]).map((repo) =>
        repo.name_with_owner
      ),
    ).toEqual(["acme/site.io"]);
  });

  it("summarizes what keeping a repository searchable costs", () => {
    expect(repositoryIndexSummary({ search_excluded: true })).toBe("Not searched");
    expect(repositoryIndexSummary({ search_excluded: false })).toBe("Not indexed yet");
    expect(
      repositoryIndexSummary({
        search_excluded: false,
        index: {
          indexed_files: 30120,
          chunks: 412004,
          memory_bytes: 1.6 * 1024 * 1024 * 1024,
          refresh_ms: 3300,
        },
      }),
    ).toBe("30,120 files · 412,004 chunks · 1.6 GB · refreshed in 3.3 s");
    expect(
      repositoryIndexSummary({
        search_excluded: false,
        index: { indexed_files: 1, chunks: 144, memory_bytes: 300_000, refresh_ms: 9 },
      }),
    ).toBe("1 file · 144 chunks · 293 KB · refreshed in 9 ms");
  });

  it("labels a search hit by path and line", () => {
    expect(searchHitLocation({ file_path: "alpha/src/lib.rs", start_line: 12 }))
      .toBe("alpha/src/lib.rs:12");
  });
});

describe("detaching with ignored files", () => {
  const source = readFileSync(
    new URL("./session-repositories-panel.ts", import.meta.url),
    "utf8",
  );

  it("binds the discard confirmation to the chat it was shown for", () => {
    // The answer to a detach can arrive after the panel moved to another
    // chat that has a repository of the same name.
    expect(source).toContain("this.#discardPrompt = { sessionId, name, message: error.message }");
    expect(source).toContain("if (sessionId !== this.#sessionId) return \"\";");
    expect(source).toContain("prompt.sessionId !== this.#sessionId) return nothing");
    expect(source).toContain("this.#detach(prompt.name, true, prompt.sessionId)");
  });

  it("describes the confirmation and focuses the action that deletes nothing", () => {
    expect(source).toContain('aria-describedby="discard-prompt-message"');
    expect(source).toContain('querySelector<HTMLButtonElement>("[data-discard-safe]")?.focus()');
    // When it closes, focus returns to the repository it was about, once
    // that row's controls are enabled again.
    expect(source).toContain("this.#returnFocusTo = closed.name;");
    expect(source).toMatch(
      /if \(name === "" \|\| this\.#busy !== "" \|\| this\.#loading\) return;/u,
    );
    expect(source).toContain("data-repository=${row.name}");
  });
});
