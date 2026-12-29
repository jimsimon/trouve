import type {
  ProtocolRegisterWorkspaceRequest,
  ProtocolWorkspace,
} from "@trouve-ai/protocol/client";

export interface DirectoryPickerAction {
  readonly pickDirectory: () => Promise<string | undefined>;
}

export interface WorkspaceRegistrationAction {
  readonly registerWorkspace: (
    request: ProtocolRegisterWorkspaceRequest,
  ) => Promise<ProtocolWorkspace>;
}

export interface WorkspaceRegistrationDraft {
  readonly path: string;
  readonly name: string;
  /** Register the path as the workspace directory whose immediate child
   * repositories chats work across, instead of as one repository (ADR 0059). */
  readonly directory: boolean;
}

export interface WorkspaceRegistrationErrors {
  readonly path?: string;
}

export const emptyWorkspaceRegistrationDraft = (): WorkspaceRegistrationDraft => ({
  path: "",
  name: "",
  directory: false,
});

const invalidWorkspacePath = (value: string): boolean => {
  const path = value.trim();
  const absolute = path.startsWith("/")
    || /^[A-Za-z]:[\\/]/u.test(path)
    || path.startsWith("\\\\");
  return path === "" || !absolute || /[\u0000-\u001f\u007f]/u.test(path);
};

export const validateWorkspaceRegistration = (
  draft: WorkspaceRegistrationDraft,
): WorkspaceRegistrationErrors =>
  invalidWorkspacePath(draft.path)
    ? {
        path: draft.directory
          ? "Enter the absolute path of the directory that contains your repositories."
          : "Enter an absolute repository path on the server host.",
      }
    : {};

export const workspaceRegistrationRequest = (
  draft: WorkspaceRegistrationDraft,
): ProtocolRegisterWorkspaceRequest => {
  const errors = validateWorkspaceRegistration(draft);
  if (errors.path !== undefined) throw new TypeError(errors.path);
  const name = draft.name.trim();
  return {
    path: draft.path.trim(),
    ...(name === "" ? {} : { name }),
    ...(draft.directory ? { kind: "directory" as const } : {}),
  };
};

/** Native selection is only path discovery. Registration remains an ordinary
 * trouve-server protocol mutation, preserving the client boundary in ADR 0023. */
export const pickAndRegisterWorkspace = async (
  picker: DirectoryPickerAction,
  protocol: WorkspaceRegistrationAction,
): Promise<ProtocolWorkspace | undefined> => {
  const path = await picker.pickDirectory();
  if (path === undefined) return undefined;
  if (invalidWorkspacePath(path)) {
    throw new TypeError("desktop directory picker returned an invalid path");
  }
  return protocol.registerWorkspace({ path });
};
