import { describe, expect, it } from "vitest";

import {
  cloneCandidates,
  filterRepositoryRows,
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
      ...(local === undefined ? {} : { local_name: local }),
    });
    expect(
      cloneCandidates([remote("alpha", "alpha"), remote("site.io")]).map((repo) =>
        repo.name_with_owner
      ),
    ).toEqual(["acme/site.io"]);
  });

  it("labels a search hit by path and line", () => {
    expect(searchHitLocation({ file_path: "alpha/src/lib.rs", start_line: 12 }))
      .toBe("alpha/src/lib.rs:12");
  });
});
