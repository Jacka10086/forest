{ lib }:
let
  inherit (lib)
    hasInfix
    hasPrefix
    hasSuffix
    mapAttrsToList
    splitString
    ;
  check = ok: message: if ok then true else throw "Forest Ground: ${message}";
  matches = pattern: value: builtins.match pattern value != null;

  reserved = [
    "ground.lock"
    "forest.nix"
    "flake.nix"
    "flake.lock"
    "ground.yaml"
    "forest.yaml"
  ];
  # Nix's regex engine works on bytes. Leave Unicode ID category checks to the CLI.
  segment =
    name:
    matches "([a-zA-Z0-9_]|[^[:cntrl:] -~])([a-zA-Z0-9_.-]|[^[:cntrl:] -~])*" name
    && !(builtins.elem name reserved)
    && !(builtins.elem name [
      "__proto__"
      "constructor"
      "hasOwnProperty"
      "isPrototypeOf"
      "propertyIsEnumerable"
      "toLocaleString"
      "toString"
      "valueOf"
      "__defineGetter__"
      "__defineSetter__"
      "__lookupGetter__"
      "__lookupSetter__"
    ]);
  validPart =
    part:
    !(builtins.elem (lib.toLower part) [
      ""
      "."
      ".."
      ".git"
    ]);
  directory =
    pattern:
    let
      path = lib.removeSuffix "/*" pattern;
    in
    matches "[^[:cntrl:]]+" path
    && !(hasInfix "*" path || hasInfix "\\" path)
    && builtins.all validPart (splitString "/" path);
  # [:cntrl:] only covers ASCII in Nix. The UTF-8 encoding of U+0080..U+009F
  # consists of byte C2 followed by a byte in the range 80..9F.
  c1 =
    let
      bytes = builtins.fromJSON ''"\u0080\u009f"'';
    in
    "${builtins.substring 0 1 bytes}[${builtins.substring 1 1 bytes}-${builtins.substring 3 1 bytes}]";
  # SemVer allows leading zeros in build metadata, not in numeric prerelease identifiers.
  validVersion =
    version:
    let
      number = "(0|[1-9][0-9]*)";
      pre = "(${number}|[0-9]*[a-zA-Z-][a-zA-Z0-9-]*)";
      build = "[a-zA-Z0-9-]+";
    in
    builtins.isString version
    && matches "${number}[.]${number}[.]${number}(-${pre}([.]${pre})*)?([+]${build}([.]${build})*)?" version;
  # These labels are included in Nix store snapshots and CLI output.
  validRemoteUrl =
    url:
    let
      user = "[a-zA-Z0-9._-]+@";
      host = "[a-zA-Z0-9][a-zA-Z0-9.-]*";
      prefix = "((https://|ssh://(${user})?)${host}(:[0-9]+)?/|${user}${host}:)";
    in
    builtins.isString url && matches "${prefix}[a-zA-Z0-9._~%+-][a-zA-Z0-9._~%+/-]*" url;
  checkRepository = kind: r: [
    (check
      (
        if (r.location or null) == "remote" then
          r ? remoteUrl && validRemoteUrl r.remoteUrl
        else
          !(r ? remoteUrl)
      )
      "${kind} ${r.id}: remoteUrl must be a credential-free HTTPS or SSH Git URL for remote repositories only"
    )
    (check (
      !(r ? version) || validVersion r.version
    ) "Invalid version for ${kind} ${r.id}: expected SemVer")
    (check (
      (r ? versionFile) == (r ? versionField) && (!(r ? versionFile) || r ? version)
    ) "${kind} ${r.id}: versionFile and versionField require each other and version")
    (check (
      !(r ? versionFile)
      || (
        builtins.isString r.versionFile
        && matches "[^[:cntrl:]]*[.](json|toml)" r.versionFile
        && !(hasInfix "\\" r.versionFile || matches ".*${c1}.*" r.versionFile)
        && builtins.all validPart (splitString "/" r.versionFile)
      )
    ) "Unsafe versionFile for ${kind} ${r.id}: expected a relative .json or .toml path")
    (check (
      !(r ? versionField)
      || (
        builtins.isString r.versionField
        && builtins.all (key: matches "[a-zA-Z0-9_-]+" key) (splitString "." r.versionField)
      )
    ) "Invalid versionField for ${kind} ${r.id}: expected a dotted key")
  ];
  checkoutPath =
    path:
    builtins.isString path
    && matches "/[^[:cntrl:]]+" path
    && !(hasInfix "\\" path || matches ".*${c1}.*" path)
    && builtins.all (part: validPart part && !(builtins.elem part reserved)) (
      splitString "/" (lib.removePrefix "/" path)
    );
  validRef =
    ref:
    let
      qualified = builtins.match "refs/(heads|tags)/(.*)" ref;
      name = if qualified == null then ref else builtins.elemAt qualified 1;
    in
    (qualified != null || !hasPrefix "refs/" ref)
    && name != "@"
    && !(hasPrefix "-" name || hasSuffix "." name)
    && matches "[^[:cntrl:] ~^:?*]+" name
    && !(builtins.any (s: hasInfix s name) [
      ".."
      "@{"
      "["
      "\\"
    ])
    && builtins.all (part: part != "" && !(hasPrefix "." part || hasSuffix ".lock" part)) (
      splitString "/" name
    );

  shortBranch = branch: !hasPrefix "refs/" branch && validRef branch;
  overlaps = a: b: hasPrefix "${a}/" "${b}/" || hasPrefix "${b}/" "${a}/";
  validRev =
    rev: builtins.isString rev && matches "[0-9a-f]{40}([0-9a-f]{24})?" rev && !matches "0+" rev;
  # Defaults depend on ancestor IDs, never on their checkout overrides.
  checkoutPaths = treeId: {
    root = "${treeId}/root";
    leaf =
      leafId:
      let
        base = "${treeId}/leaves/${leafId}";
      in
      {
        repo = "${base}/repo";
        worktree = id: "${base}/worktrees/${id}";
      };
  };
  validId = id: builtins.all segment (splitString "/" id);
  checkPath =
    id: path:
    check (validId id) "Invalid tree ID: ${id}"
    && check (checkoutPath path) "Unsafe tree path: ${id} (${path})";
in
{
  inherit
    segment
    checkPath
    checkoutPaths
    validRev
    ;
  validate =
    ground:
    let
      root = ground.root or null;
      # Rootless flakes can check defaults relative to the Ground, but not
      # against absolute overrides until the CLI supplies the actual root.
      withIds =
        defaultPath:
        mapAttrsToList (
          id: checkout:
          checkout
          // {
            inherit id;
            path = checkout.path or (defaultPath id);
            relative = !(checkout ? path);
          }
        );
      entries = withIds (id: (checkoutPaths id).root) ground.trees;
      leaves = lib.concatMap (
        tree:
        let
          paths = (checkoutPaths tree.id).leaf;
        in
        map (leaf: leaf // { worktreePath = (paths leaf.id).worktree; }) (
          withIds (id: (paths id).repo) (tree.leaves or { })
        )
      ) entries;
      worktrees = lib.concatMap (leaf: withIds leaf.worktreePath (leaf.worktrees or { })) leaves;
      forValidation = r: if r.relative then "/${r.path}" else r.path;
      overlapsGroundPath =
        r: path:
        if r.relative then overlaps path r.path else root != null && overlaps "${root}/${path}" r.path;
      checkLocation = kind: r: [
        (check (root == null || !hasPrefix "${r.path}/" "${root}/") "Checkout overlaps Ground: ${r.path}")
        (map (
          dir:
          check (
            (kind != "Tree" || r.id != dir) && !overlapsGroundPath r (lib.removeSuffix "/*" dir)
          ) "${kind} overlaps directory: ${r.path} and ${dir}"
        ) ground.directories)
      ];
      checkEntry = r: [
        (checkRepository "Tree" r)
        (lib.optionals ((r.type or "standalone") == "submodule") [
          (check (!(r ? rev)) "Submodule Tree ${r.id} cannot specify rev")
          (check (r.ref == "HEAD") "Submodule Tree ${r.id} requires ref = HEAD")
          (check (
            r.relative || (r.defaultRepo or r.path) == r.path
          ) "Submodule Tree ${r.id} requires defaultRepo = path")
        ])
        (check (!(r ? rev) || validRev r.rev) "Invalid Tree rev for ${r.id}: expected a full Git commit ID")
        (checkPath r.id (forValidation r))
        (check (
          !(r ? defaultRepo) || checkoutPath r.defaultRepo
        ) "Unsafe defaultRepo for ${r.id}: ${r.defaultRepo}")
        (check (
          !(r ? defaultBranch) || shortBranch r.defaultBranch
        ) "Invalid defaultBranch for ${r.id}: ${r.defaultBranch}")
        (check (validRef r.ref) "Invalid Git ref for ${r.id}: ${r.ref}")
        (check (
          !(r ? environment) || matches "[a-zA-Z0-9_][a-zA-Z0-9_-]*" r.environment
        ) "Invalid devShell name: ${r.id}")
        (checkLocation "Tree" r)
      ];
      checkCheckout = kind: r: [
        (check (validId r.id) "Invalid ${kind} ID: ${r.id}")
        (check (checkoutPath (forValidation r)) "Unsafe ${kind} path: ${r.id} (${r.path})")
        (check (
          r.branch != "HEAD" && shortBranch r.branch
        ) "Invalid ${kind} branch for ${r.id}: ${r.branch}")
        (check (
          !(overlapsGroundPath r "modules" || overlapsGroundPath r "trees")
        ) "Reserved Ground module directory: ${r.path}")
        (checkLocation kind r)
      ];
      # Git refs, like checkout paths, cannot be both a file and a directory.
      nested =
        names: name:
        let
          parent = builtins.dirOf name;
        in
        parent != "/" && parent != "." && (names ? ${parent} || nested names parent);
      checkLeaf =
        leaf:
        let
          branches = builtins.groupBy (r: r.branch) ([ leaf ] ++ lib.attrValues (leaf.worktrees or { }));
        in
        [
          (checkCheckout "Leaf" leaf)
          (checkRepository "Leaf" leaf)
          (mapAttrsToList (
            branch: rows:
            check (
              builtins.length rows == 1 && !nested branches branch
            ) "Conflicting branch in Leaf ${leaf.id}: ${branch}"
          ) branches)
        ];
      paths = builtins.groupBy (r: r.path) (entries ++ leaves ++ worktrees);
    in
    [
      (check (segment ground.ground) "Invalid Ground name (meta.name): ${ground.ground}")
      (map (
        dir: check (directory dir) "Invalid directory: ${dir}. Expected a relative path or prefix/* pattern"
      ) ground.directories)
      (map checkEntry entries)
      (map checkLeaf leaves)
      (map (checkCheckout "Worktree") worktrees)
      (mapAttrsToList (
        path: rows:
        check (builtins.length rows == 1)
          "Duplicate tree path: ${path} (${lib.concatMapStringsSep ", " (r: r.id) rows})"
      ) paths)
      (map (path: check (!nested paths path) "Nested tree path: ${path}") (builtins.attrNames paths))
    ];
}
