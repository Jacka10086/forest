# forest

[![Crates.io](https://img.shields.io/crates/v/forest-cli.svg)](https://crates.io/crates/forest-cli)
[![Documentation](https://docs.rs/forest-cli/badge.svg)](https://docs.rs/forest-cli/latest/forest/)

A Rust library and CLI for managing Git repositories and worktrees with Nix.

## Installation

With `nix-command` and `flakes` enabled, run Forest or install it in your user profile:

```sh
nix run github:Jacka10086/forest/v0.1.0 -- --help
nix profile install github:Jacka10086/forest/v0.1.0
```

Or install the CLI from crates.io with Git and Nix already installed:

```sh
cargo install forest-cli --locked
```

## Usage

Create a workspace:

```sh
forest ground init work
cd work
```

In `forest.nix`, point `cli` at an existing Git repository and declare an independent checkout with a linked worktree:

```nix
{
  meta.name = "work";
  trees.cli = {
    path = "/home/alice/src/cli";
    leaves.dev = {
      branch = "main";
      worktrees.login.branch = "feat/login";
    };
  };
}
```

```sh
forest lock --apply
forest plan
forest apply --apply
forest trees
forest path 'cli#dev*login'
forest exec 'cli#dev*login' -- git status --short
```

## Rust API

The library uses Git and Nix at runtime. For both the library and the Cargo-installed CLI, set `FOREST_NIXPKGS_LIB` to the nixpkgs `lib` directory if it is not on `NIX_PATH`.

```toml
[dependencies]
forest = { package = "forest-cli", version = "0.1" }
```

```rust
use forest::Ground;

fn main() -> forest::Result<()> {
    let ground = Ground::open("./work")?;
    for change in ground.plan()?.changes {
        println!("{}: {:?}", change.id, change.action);
    }
    Ok(())
}
```

`plan()` previews changes. `apply()` rechecks the workspace before writing.
Run `cargo doc --no-deps --lib` in Forest for the API reference.

## NixOS and Home Manager

The flake exports `nixosModules.default` for system-managed workspaces and
`homeManagerModules.default` for user aliases and Zsh integration. Both use `programs.forest`.

## License

[MIT](LICENSE)
