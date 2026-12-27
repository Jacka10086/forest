{
  lib,
  rustPlatform,
  nix,
  path,
  git,
  makeWrapper,
  installShellFiles,
  stdenv,
}:
let
  nixpkgsLib = builtins.path {
    path = path + "/lib";
    name = "forest-nixpkgs-lib";
  };
  manifest = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;
in
rustPlatform.buildRustPackage {
  pname = "forest";
  inherit (manifest) version;
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./LICENSE
      ./src
      ./nix/lib
      ./nix/modules
      ./flake.nix
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;
  nativeBuildInputs = [
    makeWrapper
    installShellFiles
  ];
  nativeCheckInputs = [
    git
    nix.out
  ];
  FOREST_NIXPKGS_LIB = nixpkgsLib;
  postInstall = ''
    install -Dm644 LICENSE "$out/share/licenses/forest/LICENSE"
    wrapProgram "$out/bin/forest" --suffix PATH : ${
      lib.makeBinPath [
        git
        nix.out
      ]
    } \
      --set FOREST_NIXPKGS_LIB "${nixpkgsLib}"
  ''
  + lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
    installShellCompletion --cmd forest \
      --bash <("$out/bin/forest" completion bash) \
      --zsh <("$out/bin/forest" completion zsh) \
      --fish <("$out/bin/forest" completion fish)
  '';
  meta = {
    inherit (manifest) description;
    homepage = manifest.repository;
    license = lib.licenses.mit;
    mainProgram = "forest";
    platforms = lib.platforms.unix;
  };
}
