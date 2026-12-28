//! A real, runnable server for the `wallet` bounded context scaffolded by
//! skilj-build-kit — `cargo run --bin server`. Boots an actual `axum`
//! process serving both REST and GraphQL, prints `CommandToken` credentials
//! for `Deposit`/`Withdraw`, and then serves until killed.
//!
//! Needs `DATABASE_URL` pointing at a real Postgres (`PORT` optionally
//! overrides the default `8080`). Safe to re-run against the same database:
//! the bounded context is only created if it doesn't exist yet.
//!
//! **The admin bootstrap below is a shortcut, not the intended production
//! flow** — `skilj::dev::seed_admin` writes an admin `Role` and its grant
//! straight into the database, the way skilj's own template and
//! `skilj-demo` do. A real deployment doesn't write to
//! `roles`/`role_access_mappings` directly; instead a human claims the
//! once-only bootstrap secret `Skilj::builder(...).build()` prints, to create
//! the first superadmin, and everything past that happens over the GraphQL
//! admin console. See `docs/architecture.md` §5/§6 in the skilj repository
//! for the full picture, including how to wire a real `identity_provider` so
//! GraphQL's Role-based auth (not just the REST command tokens below)
//! actually works.
//!
//! **It only runs when `BOOTSTRAP_ADMIN=1` is set.** Left unguarded, this
//! would mint a *fresh* admin `Role`/`RoleAccessMapping`/`CommandToken`s and
//! print their live secrets to stdout on every process start — a
//! crash-loop, a redeploy, or an autoscale event all count — leaving admin
//! rows to accumulate forever and live credentials sitting in `docker logs`.
//! Set `BOOTSTRAP_ADMIN=1` the *first* time only, note the printed tokens,
//! and leave it unset for every run after that. The admin is also the role
//! startup registration runs as, so a run without it registers no new
//! types: set `BOOTSTRAP_ADMIN=1` again once after adding a slice's types.
//!
//! **Where an automation slice's background worker gets added**: after
//! `Skilj::builder(...).build()` succeeds below and before `axum::serve(...)`,
//! `tokio::spawn(...)` each processor your `build-automation` slices add (one
//! spawn per processor — see `.claude/skills/build-automation/SKILL.md`'s own
//! `processor.rs` template for the loop body). skilj 0.4.0 exposes its
//! dispatchers (`skilj.command_dispatcher()`, `projection_dispatcher()`,
//! `snapshot_dispatcher()`), but not its event broadcaster, event cache or
//! key service, which skilj-core's in-process `db::` submit functions also
//! take; see that skill for how a processor submits its command.

use skilj::Skilj;

const COMMAND_TYPES: &[&str] = &["Deposit", "Withdraw"];

// A `main` returning `Result` prints its error with `Debug`; this prints
// the message instead.
#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let database_url = std::env::var("DATABASE_URL")
        .map_err(|_| "DATABASE_URL must be set, e.g. postgres://user:pass@localhost:5432/my_app")?;
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);

    let bounded_context = my_app::wallet::BOUNDED_CONTEXT;
    let bootstrap_admin = std::env::var("BOOTSTRAP_ADMIN").ok().as_deref() == Some("1");

    // Creates the bounded context if it doesn't exist yet, and an admin
    // Role with access to it - see this file's own top doc comment.
    let admin = if bootstrap_admin {
        Some(skilj::dev::seed_admin(&database_url, "my_app admin", &[bounded_context]).await?)
    } else {
        None
    };

    let mut builder = my_app::register(Skilj::builder(database_url));
    if let Some(admin) = &admin {
        builder = builder.reconciliation_role(admin.external_subject());
    }
    let (skilj, report) = builder.build().await?;
    println!("reconciliation: registered {:?}", report.registered);
    if !report.skipped_no_access.is_empty() {
        println!(
            "reconciliation: skipped, no access yet: {:?}",
            report.skipped_no_access
        );
    }

    if let Some(admin) = admin {
        println!("\ncommand tokens (send as `authorization: Bearer <id>.<secret>`):");
        for command_type_name in COMMAND_TYPES {
            let token = admin
                .create_command_token(bounded_context, command_type_name)
                .await?;
            println!("  {bounded_context}/{command_type_name}: {token}");
        }
        admin.close().await;
    } else {
        println!(
            "\nBOOTSTRAP_ADMIN not set — skipping admin role/token minting and type registration. \
             Set BOOTSTRAP_ADMIN=1 on first boot, and once after adding new types."
        );
    }

    // Automation-slice processors get spawned here, after `skilj` exists and
    // before `axum::serve` below — see this file's own top doc comment.

    let rest = skilj.rest_router();
    let graphql = skilj.graphql_router().await?;
    let app = rest.merge(graphql);

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    println!("\nlistening on http://localhost:{port} (REST under /v1/..., GraphQL at /graphql)");

    let example_payload = serde_json::json!({ "payload": { "wallet_id": "w1", "amount": 100 } });
    println!("\nexample - deposit into wallet \"w1\":");
    println!(
        "  curl -H 'authorization: Bearer <Deposit token>' -H 'content-type: application/json' \\"
    );
    println!("       -d '{}' \\", example_payload);
    println!("       http://localhost:{port}/v1/commands/trigger");

    // On Ctrl-C or SIGTERM (what `docker stop` sends): stop taking requests
    // and finish the ones in flight, then let skilj's background work finish
    // what it's doing and close its connections.
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    let report = skilj.shutdown(std::time::Duration::from_secs(10)).await;
    if !report.aborted.is_empty() {
        println!("shutdown: aborted after the timeout: {:?}", report.aborted);
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to listen for Ctrl-C");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to listen for SIGTERM")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}
