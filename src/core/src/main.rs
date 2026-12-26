use restai::logging;
use tracing_subscriber::{Layer, layer::SubscriberExt, util::SubscriberInitExt};

use restai::{Error, config::DEFAULT_CONFIG_PATH, runtime};
use std::path::PathBuf;

#[derive(Debug, PartialEq)]
enum Action {
    Run,
    Check,
    Reload,
    Help,
    Version,
    PortalContract,
}
#[derive(Debug, PartialEq)]
struct Options {
    path: PathBuf,
    action: Action,
}
impl Options {
    fn parse(args: impl IntoIterator<Item = String>) -> restai::Result<Self> {
        let mut options = Self {
            path: DEFAULT_CONFIG_PATH.into(),
            action: Action::Run,
        };
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--config" | "-c" => {
                    options.path = args
                        .next()
                        .ok_or_else(|| Error::Config("--config requires path".into()))?
                        .into();
                }
                "--portal-contract" => options.select(Action::PortalContract)?,
                "--check" | "-t" => options.select(Action::Check)?,
                "--signal" | "-s" => {
                    let signal = args
                        .next()
                        .ok_or_else(|| Error::Config("-s requires reload".into()))?;
                    if signal != "reload" {
                        return Err(Error::Config(format!(
                            "unsupported signal {signal}; expected reload"
                        )));
                    }
                    options.select(Action::Reload)?;
                }
                "--help" | "-h" => {
                    options.action = Action::Help;
                    return Ok(options);
                }
                "--version" | "-V" => {
                    options.action = Action::Version;
                    return Ok(options);
                }
                _ => return Err(Error::Config(format!("unknown argument {arg}"))),
            }
        }
        Ok(options)
    }
    fn select(&mut self, action: Action) -> restai::Result<()> {
        if self.action != Action::Run {
            return Err(Error::Config(
                "--check, --portal-contract and -s reload are mutually exclusive and cannot be repeated".into(),
            ));
        }
        self.action = action;
        Ok(())
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    let (writer, _log_guard) = match logging::stdout() {
        Ok(logger) => logger,
        Err(error) => {
            eprintln!("restai: cannot start logger: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "restai=info".into()),
                ),
        )
        .with(
            logging::ErrorLogLayer.with_filter(tracing_subscriber::filter::filter_fn(
                logging::error_event_enabled,
            )),
        )
        .init();
    if let Err(error) = run().await {
        tracing::error!("restai runtime failed; see stderr for startup diagnostics");
        eprintln!("restai: {error}");
        logging::flush_error_logs().await;
        return std::process::ExitCode::FAILURE;
    }
    logging::flush_error_logs().await;
    std::process::ExitCode::SUCCESS
}
async fn run() -> restai::Result<()> {
    let options = Options::parse(std::env::args().skip(1))?;
    match options.action {
        Action::Help => println!(
            "restai [-c CONFIG] [--check | -s reload]\n  Default configuration: ./restai.toml\n  --portal-contract    print the Portal release contract as JSON\n  --check, -t       validate configuration without requiring API keys\n  --signal, -s reload  reload a running instance and report the result\n  --config, -c PATH    use a different configuration (also for reload)"
        ),
        Action::PortalContract => println!("{}", restai::portal::release_contract()),
        Action::Version => println!("restai {}", env!("CARGO_PKG_VERSION")),
        Action::Check => {
            runtime::load_config(&options.path).await?;
            println!("configuration is valid");
        }
        Action::Reload => {
            runtime::reload_config(&options.path).await?;
            println!("configuration reloaded");
        }
        Action::Run => runtime::run_config(&options.path).await?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(args: &[&str]) -> restai::Result<Options> {
        Options::parse(args.iter().map(|s| s.to_string()))
    }
    #[test]
    fn default_configuration_for_start_check_and_reload() {
        for (args, action) in [
            (vec![], Action::Run),
            (vec!["--portal-contract"], Action::PortalContract),
            (vec!["--check"], Action::Check),
            (vec!["-s", "reload"], Action::Reload),
        ] {
            assert_eq!(
                parse(&args).unwrap(),
                Options {
                    path: "restai.toml".into(),
                    action
                }
            );
        }
    }
    #[test]
    fn explicit_path_and_reload_order() {
        for args in [
            vec!["-c", "custom.toml", "-s", "reload"],
            vec!["-s", "reload", "--config", "custom.toml"],
        ] {
            assert_eq!(
                parse(&args).unwrap(),
                Options {
                    path: "custom.toml".into(),
                    action: Action::Reload
                }
            );
        }
    }
    #[test]
    fn invalid_or_conflicting_actions_fail() {
        for args in [
            vec!["-s"],
            vec!["-c"],
            vec!["-s", "stop"],
            vec!["-t", "-s", "reload"],
            vec!["-s", "reload", "-t"],
            vec!["-s", "reload", "-s", "reload"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
    }
}
