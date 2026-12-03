use std::{fs, path::PathBuf, process::ExitCode, time::Duration};

use rmcp::{ServiceExt, service::QuitReason};
use serde_json::{Value, json};
use slack_mcp::{
    auth,
    config::Config,
    error::Failure,
    server::{SlackServer, outcome},
};

const USAGE: &str = "Usage: slack-mcp [--credentials-file PATH] [--pretty] [--status | --call TOOL JSON | --help | --version], or slack-mcp auth login|import PATH|status|logout.";
const HELP: &str = "slack-mcp [--credentials-file PATH] [--pretty] [--status | --call TOOL JSON | --help | --version]

slack-mcp auth login          Save xoxc/xoxd browser session credentials locally (mode 0600) and verify with auth.test.
slack-mcp auth import PATH    Import SLACK_MCP_XOXC_TOKEN and SLACK_MCP_XOXD_TOKEN from an existing env file and verify.
slack-mcp auth status         Show local credential configuration without making network requests.
slack-mcp auth logout         Remove the saved local credentials file.

No action: MCP server over stdio (lazy initialization; no network or credentials needed for initialize/tools/list).
Environment: SLACK_MCP_CREDENTIALS_FILE, SLACK_MCP_XOXC_TOKEN, SLACK_MCP_XOXD_TOKEN, SLACK_MCP_REQUEST_TIMEOUT_SECS, SLACK_MCP_LOG.";

fn main() -> ExitCode {
    let mut credentials_file_override: Option<PathBuf> = None;
    let mut pretty = false;
    let mut args = Vec::new();
    let mut raw = std::env::args().skip(1);

    // Parse leading global options before the action or subcommand.
    while let Some(arg) = raw.next() {
        match arg.as_str() {
            "--pretty" => pretty = true,
            "--credentials-file" => match raw.next() {
                Some(path) if !path.trim().is_empty() && !path.starts_with('-') => {
                    credentials_file_override = Some(PathBuf::from(path));
                }
                _ => {
                    eprintln!("--credentials-file requires a non-empty path.");
                    return ExitCode::from(2);
                }
            },
            _ => {
                args.push(arg);
                args.extend(raw);
                break;
            }
        }
    }

    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--help" | "-h"] => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        ["--version"] => {
            println!("slack-mcp {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        [] if pretty => {
            eprintln!("--pretty requires a CLI action such as --status, --call, or auth.");
            return ExitCode::from(2);
        }
        _ => {}
    }

    let config = match Config::from_env_with_credentials_file(credentials_file_override) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::from(2);
        }
    };

    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        eprintln!("Could not initialize async runtime.");
        return ExitCode::FAILURE;
    };

    let exit_code = runtime.block_on(run(config, &args, pretty));
    // Bound shutdown so a blocked stdin reader on non-Linux platforms cannot hang SIGINT exit.
    runtime.shutdown_timeout(Duration::from_millis(200));
    exit_code
}

async fn run(config: Config, args: &[&str], pretty: bool) -> ExitCode {
    let recovery_config = config.clone();
    let print = |result: Result<Value, Failure>| {
        print_result(
            result.map_err(|error| auth::recover(error, &recovery_config)),
            pretty,
        )
    };

    match args {
        [] => serve(SlackServer::new(config)).await,
        ["--status"] => print(
            SlackServer::new(config)
                .execute("slack_status", json!({}))
                .await,
        ),
        ["--call", tool, arguments] => {
            let Ok(arguments) = serde_json::from_str::<Value>(arguments) else {
                eprintln!("Arguments must be valid JSON.");
                return ExitCode::from(2);
            };
            print(SlackServer::new(config).execute(tool, arguments).await)
        }
        ["auth", "status"] => print(auth::local_status(&config)),
        ["auth", "logout"] => print(auth::clear_credentials(&config.credentials_file).map(
            |removed| {
                json!({
                    "removed": removed,
                    "credentialsFile": config.credentials_file.display().to_string(),
                })
            },
        )),
        ["auth", "login"] => print(auth_login(&config).await),
        ["auth", "import", source_path] => print(auth_import(&config, source_path).await),
        ["auth", ..] => {
            eprintln!("Usage: slack-mcp auth login|import PATH|status|logout.");
            ExitCode::from(2)
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

async fn auth_login(config: &Config) -> Result<Value, Failure> {
    let creds = auth::read_login_credentials()?;
    verify_and_save_credentials(config, &creds).await
}

async fn auth_import(config: &Config, source_path: &str) -> Result<Value, Failure> {
    let content = fs::read_to_string(source_path).map_err(|_| {
        Failure::new(
            "INVALID_INPUT",
            "Could not read the source Slack credentials file.",
        )
    })?;
    let creds = auth::parse_env_credentials(&content, true)?;
    let mut status = verify_and_save_credentials(config, &creds).await?;
    status["importedTo"] = json!(config.credentials_file.display().to_string());
    Ok(status)
}

async fn verify_and_save_credentials(
    config: &Config,
    creds: &auth::Credentials,
) -> Result<Value, Failure> {
    let mut verify_config = config.clone();
    verify_config.env_xoxc = Some(creds.xoxc.clone());
    verify_config.env_xoxd = Some(creds.xoxd.clone());
    let mut status = SlackServer::new(verify_config)
        .execute("slack_status", json!({}))
        .await?;
    auth::save_credentials(&config.credentials_file, creds)?;
    status["authSource"] = json!("credentials-file");
    status["credentialStorage"] = json!("local-credentials-file-0600");
    status["credentialsFile"] = json!(config.credentials_file.display().to_string());
    Ok(status)
}

async fn serve(server: SlackServer) -> ExitCode {
    let service = match server.serve(rmcp::transport::io::stdio_pipes()).await {
        Ok(service) => service,
        Err(_) => {
            eprintln!("Could not initialize the Slack MCP stdio connection.");
            return ExitCode::FAILURE;
        }
    };
    let ct = service.cancellation_token();
    tokio::select! {
        result = service.waiting() => match result {
            Ok(QuitReason::Closed | QuitReason::Cancelled) => ExitCode::SUCCESS,
            _ => {
                eprintln!("Slack MCP connection ended unexpectedly.");
                ExitCode::FAILURE
            }
        },
        _ = tokio::signal::ctrl_c() => {
            ct.cancel();
            ExitCode::SUCCESS
        }
    }
}

fn print_result(result: Result<Value, Failure>, pretty: bool) -> ExitCode {
    let success = result.is_ok();
    let value = outcome(result);
    if pretty {
        println!(
            "{}",
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
        );
    } else {
        println!("{value}");
    }
    if success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
