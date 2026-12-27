{ lib }:
let
  inherit (import ./validate.nix { inherit lib; }) validate;

  projectRepository = lib.filterAttrs (
    name: value:
    builtins.elem name [
      "location"
      "remoteUrl"
      "visibility"
      "version"
      "versionFile"
      "versionField"
    ]
    && value != null
  );

  projectCheckout =
    checkout:
    lib.filterAttrs (_: value: value != null) {
      inherit (checkout) path branch;
    };

  # Both standalone and NixOS modules use this projection of evaluated options.
  # Keep the Ground root, private helper options and null defaults out of the JSON.
  projectGround =
    config:
    let
      ground = {
        version = 1;
        ground = config.meta.name;
        trees = builtins.mapAttrs (
          _: tree:
          lib.filterAttrs (_: value: value != null) {
            inherit (tree)
              path
              defaultRepo
              defaultBranch
              ref
              rev
              environment
              ;
          }
          // projectRepository tree
          // lib.optionalAttrs ((tree.type or "standalone") != "standalone") { inherit (tree) type; }
          // lib.optionalAttrs ((tree.leaves or { }) != { }) {
            leaves = builtins.mapAttrs (
              _: leaf:
              projectCheckout leaf
              // projectRepository leaf
              // lib.optionalAttrs ((leaf.worktrees or { }) != { }) {
                worktrees = builtins.mapAttrs (_: projectCheckout) leaf.worktrees;
              }
            ) tree.leaves;
          }
        ) config.trees;
        inherit (config) directories;
      }
      // lib.optionalAttrs (config.deployment.onRemove != "remove") {
        deployment = { inherit (config.deployment) onRemove; };
      };
    in
    builtins.deepSeq (validate (ground // { root = config.path or null; })) ground;

  # The CLI can supply the real root independently of its evaluation snapshot.
  # Pure flake outputs leave default paths absent for the CLI to fill at runtime.
  makeGroundAt =
    root: module:
    assert lib.assertMsg (
      root == null || (builtins.isString root && root != "/" && root == toString (/. + root))
    ) "Forest Ground: expected an absolute, normalized Ground path";
    projectGround
      (lib.evalModules {
        modules = [
          ../modules
          module
        ]
        ++ lib.optional (root != null) {
          options.path = lib.mkOption {
            type = lib.types.strMatching "/.+";
            readOnly = true;
            default = root;
          };
        };
      }).config;
in
{
  inherit projectGround makeGroundAt;
  makeGround = makeGroundAt null;
}
