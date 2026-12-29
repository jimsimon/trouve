/** How registered workspaces are arranged once a workspace directory exists
 * (ADR 0059): the directory is where chats live, single-repository
 * workspaces for its own child folders fold into it, and anything else is an
 * "other repository" that keeps its existing chats but starts no new ones. */

export interface DirectoryLayoutWorkspace {
  readonly id: string;
  readonly name: string;
  readonly path: string;
  readonly kind?: "repository" | "directory" | null;
}

export interface WorkspaceDirectoryLayout<T extends DirectoryLayoutWorkspace> {
  /** The workspace directory, when one is registered. */
  readonly directory: T | undefined;
  /** Single-repository workspaces whose folder is a child of the directory. */
  readonly folded: readonly T[];
  /** Single-repository workspaces elsewhere on the host. */
  readonly others: readonly T[];
}

const withoutTrailingSeparator = (path: string): string =>
  path.length > 1 ? path.replace(/[\\/]+$/u, "") : path;

const parentPath = (path: string): string => {
  const trimmed = withoutTrailingSeparator(path);
  const separator = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  if (separator < 0) return "";
  // The parent of `/repo` is the root itself.
  return separator === 0 ? trimmed.slice(0, 1) : trimmed.slice(0, separator);
};

export const workspaceDirectoryLayout = <T extends DirectoryLayoutWorkspace>(
  workspaces: readonly T[],
): WorkspaceDirectoryLayout<T> => {
  const directory = workspaces.find((workspace) => workspace.kind === "directory");
  if (directory === undefined) {
    return { directory: undefined, folded: [], others: [...workspaces] };
  }
  const directoryPath = withoutTrailingSeparator(directory.path);
  const folded: T[] = [];
  const others: T[] = [];
  for (const workspace of workspaces) {
    if (workspace.id === directory.id) continue;
    (parentPath(workspace.path) === directoryPath ? folded : others).push(workspace);
  }
  return { directory, folded, others };
};

/** Folder name of a folded workspace: the repository's name in the
 * workspace directory, shown as a chip on its chats. */
export const foldedRepositoryName = (workspace: DirectoryLayoutWorkspace): string => {
  const trimmed = withoutTrailingSeparator(workspace.path);
  const separator = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  return trimmed.slice(separator + 1) || workspace.name;
};

/** The workspace a new chat belongs to: the workspace directory whenever one
 * exists, whatever workspace the request came from. */
export const newChatWorkspaceId = <T extends DirectoryLayoutWorkspace>(
  layout: WorkspaceDirectoryLayout<T>,
  requestedWorkspaceId: string | undefined,
): string | undefined => layout.directory?.id ?? requestedWorkspaceId;
