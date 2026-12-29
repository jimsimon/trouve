import { describe, expect, it } from "vitest";

import {
  foldedRepositoryName,
  newChatWorkspaceId,
  workspaceDirectoryLayout,
} from "./workspace-directory-model.js";

const workspace = (id: string, path: string, kind: "repository" | "directory" = "repository") => ({
  id,
  name: id,
  path,
  kind,
});

describe("workspace directory layout", () => {
  it("leaves every workspace in place without a workspace directory", () => {
    const workspaces = [workspace("a", "/home/me/git/a"), workspace("b", "/srv/b")];
    const layout = workspaceDirectoryLayout(workspaces);
    expect(layout.directory).toBeUndefined();
    expect(layout.folded).toEqual([]);
    expect(layout.others).toEqual(workspaces);
    expect(newChatWorkspaceId(layout, "b")).toBe("b");
  });

  it("folds child repositories into the directory and keeps the rest apart", () => {
    const layout = workspaceDirectoryLayout([
      workspace("trouve", "/home/me/git/trouve"),
      workspace("dir", "/home/me/git/", "directory"),
      workspace("nested", "/home/me/git/group/nested"),
      workspace("elsewhere", "/srv/repos/elsewhere"),
      workspace("sibling", "/home/me/git-old/site"),
    ]);
    expect(layout.directory?.id).toBe("dir");
    expect(layout.folded.map((entry) => entry.id)).toEqual(["trouve"]);
    expect(layout.others.map((entry) => entry.id)).toEqual(["nested", "elsewhere", "sibling"]);
    // New chats always start in the workspace directory.
    expect(newChatWorkspaceId(layout, "elsewhere")).toBe("dir");
    expect(newChatWorkspaceId(layout, undefined)).toBe("dir");
  });

  it("names a folded repository by its folder", () => {
    expect(foldedRepositoryName(workspace("ws_1", "/home/me/git/simonfamily.io/")))
      .toBe("simonfamily.io");
    expect(foldedRepositoryName(workspace("ws_2", "C:\\git\\trouve"))).toBe("trouve");
  });
});
