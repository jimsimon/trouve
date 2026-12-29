import type {
  ProtocolRemoteRepository,
  ProtocolSessionRepository,
  ProtocolWorkspaceRepository,
} from "@trouve-ai/protocol/client";

/** One repository of the workspace directory as the panel presents it. */
export interface RepositoryRow {
  readonly name: string;
  readonly remote: string;
  readonly description: string;
  readonly branch: string;
  readonly attached: boolean;
  /** Branch this chat has checked out in its own worktree of the repository. */
  readonly sessionBranch: string;
  readonly searchExcluded: boolean;
}

/** Attached repositories first, then the rest, each group by name. A chat's
 * own repositories are what the user acts on most. */
export const repositoryRows = (
  repositories: readonly ProtocolWorkspaceRepository[],
  attached: readonly ProtocolSessionRepository[],
): readonly RepositoryRow[] => {
  const attachedByName = new Map(attached.map((repository) => [repository.name, repository]));
  return repositories
    .map((repository): RepositoryRow => {
      const mount = attachedByName.get(repository.name);
      return {
        name: repository.name,
        remote: repository.remote == null
          ? ""
          : `${repository.remote.owner}/${repository.remote.name}`,
        // A README that only repeats the repository's name says nothing.
        description:
          (repository.description ?? "").trim().toLowerCase() === repository.name.toLowerCase()
            ? ""
            : (repository.description ?? ""),
        branch: repository.current_branch ?? "",
        attached: mount !== undefined,
        sessionBranch: mount?.branch ?? "",
        searchExcluded: repository.search_excluded === true,
      };
    })
    .sort((left, right) =>
      Number(right.attached) - Number(left.attached) || left.name.localeCompare(right.name)
    );
};

/** Case-insensitive filter on what the catalog knows without an index. */
export const filterRepositoryRows = (
  rows: readonly RepositoryRow[],
  query: string,
): readonly RepositoryRow[] => {
  const terms = query.trim().toLowerCase().split(/\s+/u).filter((term) => term !== "");
  if (terms.length === 0) return rows;
  return rows.filter((row) => {
    const haystack = `${row.name} ${row.remote} ${row.description}`.toLowerCase();
    return terms.every((term) => haystack.includes(term));
  });
};

/** Remote repositories that are not in the workspace directory yet. */
export const cloneCandidates = (
  remote: readonly ProtocolRemoteRepository[],
): readonly ProtocolRemoteRepository[] =>
  remote.filter((repository) => repository.local_name == null);

/** `file_path:start` as a short location label for a search hit. */
export const searchHitLocation = (hit: {
  readonly file_path: string;
  readonly start_line: number;
}): string => `${hit.file_path}:${hit.start_line}`;
