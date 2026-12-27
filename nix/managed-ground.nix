{ lib, pkgs }:
name: ground:
let
  inherit (import ./lib { inherit lib; }) projectGround;
  inherit (import ./lib/validate.nix { inherit lib; }) validRev;
  projected = projectGround ground;
  inline = lib.filterAttrs (_: tree: tree ? rev) projected.trees;
  # Keep the deployed snapshot format identical for inline and file-based pins.
  declaration = projected // {
    trees = builtins.mapAttrs (_: tree: removeAttrs tree [ "rev" ]) projected.trees;
  };
  lockText = if ground.lockFile == null then null else builtins.readFile ground.lockFile;
  lock =
    if lockText != null then
      builtins.fromJSON lockText
    else if inline == { } then
      null
    else
      {
        version = 2;
        repositories = builtins.mapAttrs (_: tree: {
          inherit (tree) path ref rev;
        }) inline;
      };

  # Submodule pins come from the superproject index, never from the lock.
  inherit (declaration) trees;
  standalone = lib.filterAttrs (_: tree: (tree.type or "standalone") == "standalone") trees;
  hasLeaves = lib.any (tree: tree ? leaves) (lib.attrValues trees);
  required =
    if ground.deployment.autoApply then
      standalone
    else
      lib.filterAttrs (_: tree: tree ? leaves) standalone;
  validPin =
    id: pin:
    standalone ? ${id}
    && builtins.isAttrs pin
    &&
      builtins.attrNames pin == [
        "path"
        "ref"
        "rev"
      ]
    && pin.path == trees.${id}.path
    && pin.ref == trees.${id}.ref
    && validRev pin.rev;
  validLock =
    if ground.lockFile != null && inline != { } then
      false
    else if ground.lockFile == null && inline == { } then
      required == { } && (!ground.deployment.autoApply || trees != { })
    else
      builtins.isAttrs lock
      &&
        builtins.attrNames lock == [
          "repositories"
          "version"
        ]
      && builtins.isInt lock.version
      && lock.version == 2
      && builtins.isAttrs lock.repositories
      && lib.all (id: validPin id lock.repositories.${id}) (builtins.attrNames lock.repositories)
      && lib.all (id: lock.repositories ? ${id}) (builtins.attrNames required);
in
{
  inherit validLock hasLeaves;
  manifest =
    assert lib.assertMsg validLock "Invalid lock for Forest Ground '${name}'";
    pkgs.writeTextFile {
      name = "forest-ground-${name}.json";
      text = builtins.toJSON {
        version = 1;
        inherit (ground) path;
        inherit declaration lock;
      };
      # Nix's fromJSON silently collapses duplicate keys. Reject ambiguous source
      # locks before publishing the manifest, as the CLI does for local locks.
      checkPhase = lib.optionalString (ground.lockFile != null) ''
        ${pkgs.buildPackages.python3}/bin/python3 -I - ${builtins.toFile "forest.lock" lockText} <<'PY'
        import json, sys
        def unique(pairs):
            if len(dict(pairs)) != len(pairs):
                raise ValueError('duplicate key in Forest lock')
        with open(sys.argv[1], encoding='utf-8') as source:
            json.load(source, object_pairs_hook=unique)
        PY
      '';
    };
}
