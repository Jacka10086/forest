# forest

A Rust library and CLI for managing Git repositories and worktrees with Nix.

## Installation

With `nix-command` and `flakes` enabled, run Forest from the repository root:

```sh
nix run . -- --help
```

Or install it in your user profile:

```sh
nix profile install .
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

From a neighboring Cargo project, add the local checkout. The library uses Git and Nix at runtime. Set `FOREST_NIXPKGS_LIB` to the nixpkgs `lib` directory if it is not on `NIX_PATH`.

```toml
[dependencies]
forest = { package = "forest-cli", path = "../forest" }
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
