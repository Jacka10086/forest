{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.forest;
  inherit (lib) mkOption types;
  grounds = lib.filterAttrs (_: g: g.enable) cfg.grounds;
  managed = lib.filterAttrs (
    _: g: g.managed || g.user != "" || g.lockFile != null || g.trees != { } || g.directories != [ ]
  ) grounds;
  definitions = lib.mapAttrs (import ./managed-ground.nix { inherit lib pkgs; }) managed;
  applyGrounds = lib.filterAttrs (_: g: g.deployment.autoApply) managed;
  # Keep reconciling an owned Ground after its last Leaf or Tree disappears.
  # The manifest path in the unit changes with the declaration, triggering a restart.
  leafGrounds = lib.filterAttrs (_: g: g.user != "") managed;
  provisionGrounds = lib.filterAttrs (
    name: g: g.deployment.autoApply || definitions.${name}.hasLeaves
  ) managed;
  applyName = name: "forest-apply-${name}";
  leavesName = name: "forest-leaves-${name}";

  # Extend the shared Tree submodule only on NixOS, where the Ground has a path.
  inherit (import ./lib/validate.nix { inherit lib; }) checkPath;
  validManagedPath = path: path != "/" && path == toString (/. + path);
  checkout =
    root:
    { name, config, ... }:
    {
      options.absolutePath = mkOption {
        type = types.str;
        readOnly = true;
        description = "Absolute checkout path on this host.";
      };
      config.absolutePath =
        assert lib.assertMsg (validManagedPath root) "Invalid Forest Ground path: ${root}";
        assert checkPath name config.path;
        config.path;
    };

  mkDeployment =
    name: ground:
    {
      description,
      args,
      after ? [ ],
      serviceConfig ? { },
    }:
    {
      inherit description;
      wantedBy = [ "multi-user.target" ];
      after = [
        "local-fs.target"
        "systemd-tmpfiles-setup.service"
      ]
      ++ after;
      unitConfig = {
        RequiresMountsFor = ground.path;
      }
      // lib.optionalAttrs (!(provisionGrounds ? ${name})) {
        # Cleanup alone must not create a missing Ground.
        ConditionPathIsDirectory = ground.path;
      };
      environment.FOREST_GROUND_FILE = toString definitions.${name}.manifest;
      path = [ pkgs.git ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        # Building an individual unit bypasses the system-wide NixOS assertions.
        User =
          assert lib.assertMsg (validUser ground.user) "Forest Ground '${name}' requires a non-root user.";
          ground.user;
        NoNewPrivileges = true;
        ExecStart = lib.escapeShellArgs (
          [
            (lib.getExe cfg.package)
            "-C"
            ground.path
          ]
          ++ args
        );
      }
      // serviceConfig;
    };
  mkApply =
    name: ground:
    mkDeployment name ground {
      description = "Apply the locked Forest Ground ${name}";
      args = [
        "apply"
        "--apply"
      ]
      ++ lib.optional (!ground.deployment.allowDirty) "--require-clean";
    };
  mkLeaves =
    name: ground:
    mkDeployment name ground {
      description = "Reconcile declared Leaves for Forest Ground ${name}";
      args = [
        "leaf"
        "apply"
        "--apply"
      ];
      # Serialize mutations without pulling in full apply or changing consumer dependencies.
      after = lib.optional ground.deployment.autoApply "${applyName name}.service";
      serviceConfig.RestrictAddressFamilies = "AF_UNIX";
    };
  consumers = lib.unique (
    lib.concatMap (ground: ground.deployment.consumers) (lib.attrValues applyGrounds)
  );
  dependencies =
    service:
    let
      required = lib.filterAttrs (_: ground: lib.elem service ground.deployment.consumers) applyGrounds;
      requires = map (name: "${applyName name}.service") (lib.attrNames required);
    in
    {
      inherit requires;
      after = requires;
    };
  validUser =
    user:
    builtins.match "[a-zA-Z_][a-zA-Z0-9_-]*" user != null
    && user != "root"
    && config.users.users ? ${user}
    && (config.users.users.${user}.uid == null || config.users.users.${user}.uid > 0);
  validGround = name: g: {
    assertion =
      builtins.match "[a-zA-Z0-9_][a-zA-Z0-9_-]*" name != null
      && !(lib.elem name [
        "outPath"
        "__toString"
      ])
      && g.meta.name == name
      && !(lib.elem ".." (lib.splitString "/" g.path))
      && (!(managed ? ${name}) || validManagedPath g.path)
      && (!g.deployment.autoApply || (managed ? ${name} && !(lib.elem (applyName name) consumers)))
      && (!(leafGrounds ? ${name}) || !(lib.elem (leavesName name) consumers))
      && (!(provisionGrounds ? ${name} || leafGrounds ? ${name}) || validUser g.user);
    message = "Invalid Forest Ground '${name}': check name, path, deployment, user and consumer dependencies.";
  };
in
{
  options.programs.forest = {
    enable = lib.mkEnableOption "Forest workspace management";
    package = mkOption {
      type = types.package;
      default = pkgs.callPackage ../default.nix { };
      description = "Forest CLI used by interactive users and systemd units.";
    };
    grounds = mkOption {
      default = { };
      description = "Grounds on this host. Checkouts are not copied into the Nix store.";
      type = types.attrsOf (
        types.submoduleWith {
          modules = [
            ./modules
            (
              { name, config, ... }:
              {
                config.meta.name = lib.mkDefault name;
                options = {
                  trees = mkOption {
                    type = types.attrsOf (types.submoduleWith { modules = [ (checkout config.path) ]; });
                  };
                  enable = mkOption {
                    type = types.bool;
                    default = true;
                    description = "Whether to register this Ground.";
                  };
                  path = mkOption {
                    type = types.strMatching "/[a-zA-Z0-9_./+-]+";
                    description = "Absolute path of the Ground.";
                  };
                  user = mkOption {
                    type = types.str;
                    default = "";
                    description = "Unprivileged owner. Setting this enables Leaf reconciliation even when no Leaves remain. Required for declared Leaves and automatic deployment.";
                  };
                  managed = lib.mkEnableOption "a NixOS-managed Ground even when there are no declarations or lock file";
                  lockFile = mkOption {
                    type = types.nullOr types.path;
                    default = null;
                    description = "Source ground.lock to deploy with the declaration. Never include credentials.";
                  };
                  deployment.autoApply = lib.mkEnableOption "applying the complete deployed lock at boot and on configuration changes";
                  deployment.allowDirty = lib.mkEnableOption "allowing dirty checkouts during automatic apply without overwriting local changes";
                  deployment.consumers = mkOption {
                    type = types.listOf (types.strMatching "[a-zA-Z0-9_@-]+(\\.[a-zA-Z0-9_@-]+)*");
                    default = [ ];
                    description = "NixOS services (without .service) that require and start after this Ground's apply service when autoApply is enabled.";
                  };
                };
              }
            )
          ];
        }
      );
    };
  };

  config = lib.mkIf cfg.enable {
    assertions =
      lib.mapAttrsToList validGround grounds
      ++ lib.mapAttrsToList (name: definition: {
        assertion = definition.validLock;
        message = "Invalid or stale lock for Forest Ground '${name}'. Use either Tree rev fields or lockFile. Pin standalone Trees with Leaves, or all standalone Trees for autoApply. Never pin submodules.";
      }) definitions
      ++ [
        {
          assertion = lib.allUnique (map (g: g.path) (lib.attrValues managed));
          message = "NixOS-managed Forest Grounds must have distinct paths.";
        }
      ];
    environment.systemPackages = [ cfg.package ];
    environment.etc = {
      "forest/grounds.json".text = builtins.toJSON (
        lib.mapAttrs (
          name: g:
          if managed ? ${name} then
            {
              inherit (g) path;
              manifest = toString definitions.${name}.manifest;
            }
          else
            g.path
        ) grounds
      );
    }
    // lib.mapAttrs' (
      name: definition: lib.nameValuePair "forest/grounds/${name}.json" { source = definition.manifest; }
    ) definitions;
    # The ':' prefixes apply permissions and ownership only on creation.
    systemd.tmpfiles.rules = lib.mapAttrsToList (
      _: g: "d ${g.path} :0755 :${g.user} :${config.users.users.${g.user}.group} -"
    ) (lib.filterAttrs (_: g: validUser g.user) provisionGrounds);
    systemd.services =
      lib.mapAttrs' (name: g: lib.nameValuePair (applyName name) (mkApply name g)) applyGrounds
      // lib.mapAttrs' (name: g: lib.nameValuePair (leavesName name) (mkLeaves name g)) leafGrounds
      // lib.genAttrs consumers dependencies;
  };
}
