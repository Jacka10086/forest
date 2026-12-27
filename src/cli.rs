use anyhow::Result;
use clap::{arg, Arg, Command};
use clap_complete::Shell;

fn selection(cmd: Command) -> Command {
    cmd.arg(
        arg!([selectors] ... "IDs, globs or GROUND:TREE[#LEAF[*WORKTREE]] addresses (quote stars)"),
    )
    .arg(arg!(--config <FILE> "Read a workspace mapping relative to cwd"))
}

fn mutation(cmd: Command) -> Command {
    cmd.arg(arg!(--apply "Apply changes instead of previewing"))
        .arg(arg!(--"dry-run" "Preview only (default)"))
}

fn layout() -> Vec<Command> {
    vec![
        Command::new("import")
            .about("Create a live view of submodules")
            .arg(arg!(--submodules).required(true)),
        mutation(
            Command::new("move")
                .about("Stage a submodule move")
                .args([arg!(<from>), arg!(<to>)]),
        ),
        selection(Command::new("plan").about("Preview layout, pin and project version changes")),
        mutation(selection(
            Command::new("apply")
                .about("Reconcile Trees, Leaves, Worktrees and pins or stage submodule moves")
                .arg(arg!(--"require-clean" "Refuse dirty checkouts even when already pinned")),
        )),
    ]
}

fn tree() -> Command {
    let repo = arg!(--repo <PATH> "Absolute path to the default local source repository")
        .alias("default-repo");
    let branch = arg!(--branch <NAME> "Default source branch or HEAD").alias("default-branch");
    selection(
        Command::new("tree")
            .about("Manage local Git projects and defaults for new Leaves")
            .subcommand_precedence_over_arg(true)
            .subcommand(selection(Command::new("list").about("List matching trees")))
            .subcommand(mutation(
                Command::new("config")
                    .about("Show or override the local source for new Leaves")
                    .args([arg!(<id>), repo.clone(), branch.clone()])
                    .arg(
                        arg!(--reset "Clear user overrides").conflicts_with_all(["repo", "branch"]),
                    ),
            ))
            .subcommand(mutation(
                Command::new("add")
                    .about("Register an existing local Git project for this user")
                    .args([
                        arg!(<id>),
                        arg!(--path <PATH> "Absolute checkout path (default: GROUND/TREE/root)"),
                        repo,
                        branch,
                    ]),
            ))
            .subcommand(mutation(
                Command::new("forget")
                    .about("Forget a user registration or override without deleting files")
                    .arg(arg!(<id>)),
            ))
            .subcommand(
                Command::new("info")
                    .about("Show tree metadata")
                    .arg(arg!(<id>)),
            ),
    )
}

fn checkout(name: &'static str) -> Command {
    let (about, parent, create, path) = if name == "worktree" {
        (
            "Manage linked Git worktrees of an independent Leaf",
            "leaf",
            "Link a worktree to a Leaf (e.g. work:app#dev topic)",
            "Absolute destination (default: GROUND/TREE/leaves/LEAF/worktrees/WORKTREE)",
        )
    } else {
        (
            "Manage independent local Git repositories created from Trees",
            "tree",
            "Create an independent Leaf from a Tree",
            "Absolute destination (default: GROUND/TREE/leaves/LEAF/repo)",
        )
    };
    Command::new(name)
        .about(about)
        .subcommand_required(true)
        .subcommand(mutation(
            Command::new("new").about(create).args([
                Arg::new("source").value_name(parent).required(true),
                Arg::new("name")
                    .value_name(name)
                    .required(true)
                    .help("New ID (also the default branch)"),
                arg!(--path <PATH>).help(path),
                arg!(--from <NAME> "Source branch or HEAD"),
                arg!(--branch <NAME> "Destination branch"),
            ]),
        ))
        .subcommand(mutation(Command::new("apply").about(
            "Reconcile declared Leaves and Worktrees, including moves and removals",
        )))
        .subcommand(
            Command::new("info")
                .about("Show checkout metadata")
                .arg(arg!(<id>)),
        )
        .subcommand(
            Command::new("list")
                .about("List checkouts, optionally filtered by parent")
                .arg(Arg::new("source").value_name(parent)),
        )
        .subcommand(mutation(
            Command::new("forget")
                .about("Forget a user registration without deleting files")
                .arg(arg!(<id>)),
        ))
}

fn pin_command(op: &'static str) -> Command {
    let about = if op == "lock" {
        "Record clean standalone HEADs in ground.lock"
    } else {
        "Refresh standalone pins or stage submodule Gitlinks from clean HEADs"
    };
    mutation(Command::new(op).about(about))
        .arg(arg!([selectors] ... "Tree IDs, globs or GROUND:TREE addresses"))
        .arg(arg!(--"lock-file" <FILE> "Source lock to maintain for a NixOS-managed Ground, relative to cwd"))
}

fn ground() -> Command {
    let mut cmd = Command::new("ground").about("Inspect or version the Ground manifest");
    for (op, about) in [
        ("init", "Create an empty Ground with forest.nix"),
        ("export", "Capture tree HEADs in a new Ground"),
    ] {
        let mut sub = Command::new(op).about(about).args([
            arg!(<directory>),
            arg!(--name <NAME>),
            arg!(--flake <INPUT> "Generate flake.nix using this Forest flake URL"),
        ]);
        if op == "export" {
            sub = sub.arg(arg!(--config <FILE>));
        }
        cmd = cmd.subcommand(sub);
    }
    cmd = cmd.subcommands([pin_command("lock"), pin_command("update")]);
    cmd.subcommand(Command::new("log").about("Show manifest history"))
        .subcommand(mutation(
            Command::new("checkout")
                .about("Switch only the Ground revision")
                .arg(arg!(<revision>)),
        ))
}

fn program() -> Arg {
    arg!([program] ... "Command and literal arguments after --").last(true)
}

fn app() -> Command {
    let mut cmd = Command::new("forest")
        .version(env!("CARGO_PKG_VERSION"))
        .about(env!("CARGO_PKG_DESCRIPTION"))
        .arg(arg!(-C --root <PATH> "Workspace directory").global(true))
        .arg(
            Arg::new("ground-name")
                .short('G')
                .long("ground")
                .value_name("NAME")
                .help("Registered Ground name (alternative to -C or GROUND: selectors)")
                .global(true)
                .conflicts_with("root"),
        )
        .arg(arg!(--json "Print machine-readable results where supported").global(true))
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(Command::new("init").about("Create a discovery workspace in forest.nix"))
        .subcommands(layout())
        .subcommand(
            Command::new("submodule")
                .about("Manage legacy Git submodules")
                .subcommand_required(true)
                .subcommands(layout()),
        )
        .subcommand(ground())
        .subcommand(
            Command::new("version")
                .about("Manage declared project versions (use --version for the CLI version)")
                .subcommand_required(true)
                .subcommand(mutation(Command::new("sync")
                    .about("Preview or write versions in project manifests and local lockfiles")
                    .arg(arg!([selectors] ... "Exact Tree or TREE#LEAF addresses; omit for all declared versions")))),
        )
        .subcommand(
            Command::new("eval").about("Evaluate the Nix declaration without reading ground.lock"),
        )
        .subcommands([pin_command("lock"), pin_command("update")])
        .subcommand(tree())
        .subcommand(checkout("leaf"))
        .subcommand(checkout("worktree"))
        .subcommand(Command::new("grounds").about("List registered Ground aliases"))
        .subcommand(Command::new("nix").about("Export the Ground as JSON"))
        .subcommand(
            Command::new("completion")
                .about("Generate shell completions")
                .arg(arg!(<shell>).value_parser(clap::value_parser!(Shell))),
        )
        .subcommand(selection(
            Command::new("status")
                .about("Show Git refs, commits and changes")
                .arg(arg!(--changed)),
        ));
    for (op, about) in [
        ("scan", "Discover checkouts without a manifest"),
        ("list", "List IDs, kinds and paths"),
        ("trees", "List trees and locked commits"),
        ("path", "Resolve one checkout or the workspace root"),
        ("doctor", "Check repositories, Git pins and metadata"),
    ] {
        cmd = cmd.subcommand(selection(Command::new(op).about(about)));
    }
    cmd = cmd.subcommand(
        selection(
            Command::new("exec").about("Execute a command in each selected local repository"),
        )
        .arg(
            arg!(-j --jobs <COUNT> "Concurrency (1–32)")
                .default_value("4")
                .value_parser(clap::value_parser!(usize)),
        )
        .arg(program()),
    );
    for (op, about) in [
        ("env", "Resolve the Nix development shell"),
        ("shell", "Enter a Nix development shell"),
        ("run", "Run a command in the resolved shell"),
    ] {
        let mut sub = Command::new(op).about(about).args([
            arg!([tree]),
            arg!(--flake <REFERENCE>),
            arg!(--"dry-run"),
        ]);
        if op == "run" {
            sub = sub.arg(program());
        }
        cmd = cmd.subcommand(sub);
    }
    cmd
}

pub async fn run() -> Result<(String, bool)> {
    let mut cmd = app();
    if std::env::args_os().len() == 1 {
        return Ok((cmd.render_help().to_string(), true));
    }
    let args = cmd
        .try_get_matches_from_mut(std::env::args_os())
        .unwrap_or_else(|err| {
            if err.use_stderr() {
                eprint!("{err}");
                std::process::exit(1);
            }
            err.exit()
        });
    if let Some(m) = args.subcommand_matches("completion") {
        clap_complete::generate(
            *m.get_one::<Shell>("shell").unwrap(),
            &mut cmd,
            "forest",
            &mut std::io::stdout(),
        );
        return Ok((String::new(), true));
    }
    forest::run_cli(&args).await
}

#[test]
fn valid_cli() {
    app().debug_assert();
}
