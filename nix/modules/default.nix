{
  config,
  lib,
  options,
  ...
}:
let
  inherit (lib) mkOption types;
  inherit (import ../lib/validate.nix { inherit lib; }) checkoutPaths;
  rooted = options ? path;

  # These two keys cause Nix to coerce the whole map during JSON serialization.
  checkKeys =
    attrs:
    if attrs ? outPath || attrs ? __toString then
      throw "Forest Ground: outPath and __toString are reserved Nix JSON keys; choose a different name"
    else
      attrs;

  optionalString =
    description:
    mkOption {
      inherit description;
      type = types.nullOr types.str;
      default = null;
    };

  repositoryOptions = {
    location = mkOption {
      type = types.nullOr (
        types.enum [
          "local"
          "remote"
        ]
      );
      default = null;
      description = "Whether this repository is local-only or has a remote. Omit if unknown.";
    };
    remoteUrl = optionalString "Credential-free HTTPS or SSH Git URL. Required only for remote repositories; never configures Git.";
    visibility = mkOption {
      type = types.nullOr (
        types.enum [
          "public"
          "private"
        ]
      );
      default = null;
      description = "Declared remote visibility. Informational only; Forest never changes access permissions.";
    };
    version = optionalString "Desired SemVer for this checkout only. The manifest is auto-detected unless versionFile and versionField are set.";
    versionFile = optionalString "JSON or TOML manifest path relative to this checkout, used with version and versionField.";
    versionField = optionalString "Dotted key in versionFile, for example package.version.";
  };

  checkoutPath =
    options: relative:
    mkOption (
      {
        type = types.nonEmptyStr;
        # Only omission in a rootless flake is unresolved; explicit null is invalid.
        apply = path: if options.path.isDefined then path else null;
        description = "Absolute local checkout path, inside or outside the Ground. Defaults to <ground>/${relative}.";
      }
      // lib.optionalAttrs rooted { default = "${config.path}/${relative}"; }
    );

  checkoutOptions = options: name: relative: {
    path = checkoutPath options relative;
    branch = mkOption {
      type = types.nonEmptyStr;
      default = name;
      description = "Short local branch name, defaulting to this checkout's ID.";
    };
  };

  worktree =
    paths:
    { name, options, ... }:
    {
      options = checkoutOptions options name (paths.worktree name);
    };
  leaf =
    treePaths:
    { name, options, ... }:
    let
      paths = treePaths.leaf name;
    in
    {
      options =
        checkoutOptions options name paths.repo
        // repositoryOptions
        // {
          worktrees = mkOption {
            type = types.attrsOf (types.submodule (worktree paths));
            default = { };
            apply = checkKeys;
            description = "Linked Git worktrees keyed by ID within this Leaf. Each uses a distinct branch in the Leaf repository.";
          };
        };
    };

  tree =
    { name, options, ... }:
    let
      paths = checkoutPaths name;
    in
    {
      options = repositoryOptions // {
        type = mkOption {
          type = types.enum [
            "standalone"
            "submodule"
          ];
          default = "standalone";
          description = ''
            Standalone Trees use rev or ground.lock for pins. For a submodule,
            Forest reads the Gitlink from the containing superproject's index at
            runtime. Leave rev unset, ref at HEAD and defaultRepo at the Tree’s root checkout path.
          '';
        };
        leaves = mkOption {
          type = types.attrsOf (types.submodule (leaf paths));
          default = { };
          apply = checkKeys;
          description = "Independent Git repositories keyed by Leaf ID within this Tree, initialized at the Tree pin.";
        };
        path = checkoutPath options paths.root;
        rev = optionalString "Full local commit ID pinned in Nix instead of a Ground lock file.";
        defaultRepo = optionalString "Absolute local source repository for new Leaves. Defaults to the Tree’s root checkout path.";
        defaultBranch = optionalString "Short local branch name or HEAD for new Leaves. Defaults to HEAD.";
        ref = mkOption {
          type = types.nonEmptyStr;
          default = "HEAD";
          description = "Local Git branch, tag or HEAD to resolve when updating the lock.";
        };
        environment = optionalString "Name of a devShell provided by the Ground flake.";
      };
    };
in
{
  options = {
    meta.name = mkOption {
      type = types.nonEmptyStr;
      description = "Name of this Ground.";
    };
    deployment.onRemove = mkOption {
      type = types.enum [
        "remove"
        "retain"
        "trash"
      ];
      default = "remove";
      description = ''
        By default, remove only clean undeclared Worktrees, keeping their branches,
        and move undeclared Leaf repositories to trash. Use trash to move both to
        the recovery area or retain to leave both in place. Trees are always retained.
      '';
    };
    trees = mkOption {
      type = types.attrsOf (types.submoduleWith { modules = [ tree ]; });
      default = { };
      apply = checkKeys;
      description = "Independent Git checkouts keyed by Tree ID. Slashes in IDs do not create groups.";
    };
    directories = mkOption {
      type = types.listOf types.nonEmptyStr;
      default = [ ];
      description = "Non-repository directories, as relative paths or prefix/* patterns.";
    };
  };
}
