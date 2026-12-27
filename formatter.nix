{
  writeShellApplication,
  cargo,
  rustfmt,
  nixfmt-rfc-style,
  git,
}:
writeShellApplication {
  name = "forest-fmt";
  runtimeInputs = [
    cargo
    rustfmt
    nixfmt-rfc-style
    git
  ];
  text = ''
    cd "$(git rev-parse --show-toplevel)"
    # Keep formatting local to Forest; never descend into nested user checkouts.
    shopt -s nullglob
    nix_files=(*.nix nix/*.nix nix/lib/*.nix nix/modules/*.nix)
    case "$*" in
      "" | .)
        cargo fmt --all
        nixfmt "''${nix_files[@]}"
        ;;
      --check)
        cargo fmt --all -- --check
        nixfmt --check "''${nix_files[@]}"
        ;;
      *) echo 'Usage: nix fmt [-- --check]' >&2; exit 2 ;;
    esac
  '';
}
