//! Config-resolution tests: CLI flags > env > config file > defaults.

mod fixtures;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use snail::config::{
    CliFlags, Config, ConfigError, FileConfig, JobsSection, McpSection, NotifyMode, ServerSection,
    ServerSpec, SessionSection, UiSection,
};

fn env_none(_key: &str) -> Option<String> {
    None
}

fn env_some(map: HashMap<String, String>) -> impl Fn(&str) -> Option<String> {
    move |key| map.get(key).cloned()
}

fn map_from(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn file_with_server_and_workspace(command: &str, args: &[&str], workspace: &Path) -> FileConfig {
    FileConfig {
        server: ServerSection {
            command: Some(command.to_string()),
            args: args.iter().map(|s| s.to_string()).collect(),
        },
        session: SessionSection {
            workspace: Some(workspace.to_path_buf()),
        },
        ..Default::default()
    }
}

fn workspace_flag(tag: &str, subdir: &str) -> PathBuf {
    fixtures::temp_dir(tag).join(subdir)
}

#[test]
fn mcp_defaults_enabled_and_file_can_disable() {
    let workspace = workspace_flag("ws", "mcp-ws");
    let cli = CliFlags {
        server_command: Some("cmd".to_string()),
        workspace: None,
    };
    let config = Config::resolve(cli.clone(), env_none, FileConfig::default(), &workspace).unwrap();
    assert!(config.mcp_enabled, "MCP registration defaults to on");

    let file = FileConfig {
        mcp: McpSection {
            enabled: Some(false),
        },
        ..Default::default()
    };
    let config = Config::resolve(cli, env_none, file, &workspace).unwrap();
    assert!(!config.mcp_enabled);
}

#[test]
fn notify_on_turn_defaults_to_osc_and_parses_from_file() {
    let workspace = workspace_flag("ws", "notify-ws");
    let cli = CliFlags {
        server_command: Some("cmd".to_string()),
        workspace: None,
    };
    let config = Config::resolve(cli.clone(), env_none, FileConfig::default(), &workspace).unwrap();
    assert_eq!(config.notify_on_turn, NotifyMode::Osc);

    let dir = fixtures::temp_dir("config-notify");
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        "[server]\ncommand = \"my-agent\"\n\n[ui]\nnotify_on_turn = \"toast\"\n",
    )
    .expect("write config");
    let config = Config::from_file(cli, env_none, &dir, &path).unwrap();
    assert_eq!(config.notify_on_turn, NotifyMode::Toast);
}

#[test]
fn cli_server_command_beats_env_and_file() {
    let workspace = workspace_flag("ws", "cli-ws");
    let cli = CliFlags {
        server_command: Some("cli-cmd".to_string()),
        workspace: Some(workspace.clone()),
    };
    let env = env_some(map_from(&[("SNAIL_ACP_SERVER_COMMAND", "env-cmd")]));
    let file = file_with_server_and_workspace("file-cmd", &[], &workspace);
    let config = Config::resolve(cli, env, file, &workspace).unwrap();
    assert_eq!(
        config.server,
        ServerSpec::CommandLine("cli-cmd".to_string())
    );
    // CLI workspaces are absolute already (temp_dir returns absolute paths)
    assert_eq!(config.workspace, workspace);
}

#[test]
fn env_server_command_beats_file() {
    let file_ws = workspace_flag("ws", "file-ws");
    let cli = CliFlags::default();
    let env = env_some(map_from(&[("SNAIL_ACP_SERVER_COMMAND", "env-cmd")]));
    let file = file_with_server_and_workspace("file-cmd", &[], &file_ws);
    let config = Config::resolve(cli, env, file, &file_ws).unwrap();
    assert_eq!(
        config.server,
        ServerSpec::CommandLine("env-cmd".to_string())
    );
}

#[test]
fn file_server_command_when_no_cli_or_env() {
    let file_ws = workspace_flag("ws", "file-ws");
    let cli = CliFlags::default();
    let file = file_with_server_and_workspace("file-cmd", &["--server", "http://x"], &file_ws);
    let config = Config::resolve(cli, env_none, file, &file_ws).unwrap();
    assert_eq!(
        config.server,
        ServerSpec::Structured {
            command: "file-cmd".to_string(),
            args: vec!["--server".to_string(), "http://x".to_string()],
        }
    );
}

#[test]
fn missing_server_command_is_an_error() {
    let cli = CliFlags::default();
    let workspace = workspace_flag("ws", "cwd");
    let err = Config::resolve(cli, env_none, FileConfig::default(), &workspace).unwrap_err();
    assert_eq!(err, ConfigError::NoServerCommand);
}

#[test]
fn cli_workspace_beats_env_and_file() {
    let cli_ws = workspace_flag("ws", "cli-ws");
    let file_ws = workspace_flag("ws", "file-ws");
    let env_ws = workspace_flag("ws", "env-ws");
    let cli = CliFlags {
        server_command: Some("cmd".to_string()),
        workspace: Some(cli_ws.clone()),
    };
    let env = env_some(map_from(&[("SNAIL_WORKSPACE", env_ws.to_str().unwrap())]));
    let file = file_with_server_and_workspace("cmd", &[], &file_ws);
    let config = Config::resolve(cli, env, file, &workspace_flag("ws", "cwd")).unwrap();
    assert_eq!(config.workspace, cli_ws);
}

#[test]
fn env_workspace_beats_file() {
    let cli = CliFlags {
        server_command: Some("cmd".to_string()),
        workspace: None,
    };
    let env_ws = workspace_flag("ws", "env-ws");
    let file_ws = workspace_flag("ws", "file-ws");
    let env = env_some(map_from(&[("SNAIL_WORKSPACE", env_ws.to_str().unwrap())]));
    let file = file_with_server_and_workspace("cmd", &[], &file_ws);
    let config = Config::resolve(cli, env, file, &workspace_flag("ws", "cwd")).unwrap();
    assert_eq!(config.workspace, env_ws);
}

#[test]
fn file_workspace_when_no_cli_or_env() {
    let cli = CliFlags {
        server_command: Some("cmd".to_string()),
        workspace: None,
    };
    let file_ws = workspace_flag("ws", "file-ws");
    let file = file_with_server_and_workspace("cmd", &[], &file_ws);
    let config = Config::resolve(cli, env_none, file, &workspace_flag("ws", "cwd")).unwrap();
    assert_eq!(config.workspace, file_ws);
}

#[test]
fn default_workspace_is_cwd() {
    let cli = CliFlags {
        server_command: Some("cmd".to_string()),
        workspace: None,
    };
    let cwd = workspace_flag("ws", "cwd");
    let config = Config::resolve(cli, env_none, FileConfig::default(), &cwd).unwrap();
    assert_eq!(config.workspace, cwd);
}

#[test]
fn defaults_for_ui_and_jobs() {
    let cli = CliFlags {
        server_command: Some("cmd".to_string()),
        workspace: None,
    };
    let cwd = workspace_flag("ws", "cwd");
    let config = Config::resolve(cli, env_none, FileConfig::default(), &cwd).unwrap();
    assert!(config.echo_thoughts);
    assert!(config.thoughts_collapsed);
    assert_eq!(config.tool_timeline_limit, 20);
    assert_eq!(config.jobs_concurrency, 1);
    assert!(config.startup_animation);
    assert_eq!(config.startup_animation_ms, 2000);
}

#[test]
fn file_values_loaded() {
    let cli = CliFlags {
        server_command: Some("cmd".to_string()),
        workspace: None,
    };
    let cwd = workspace_flag("ws", "cwd");
    let file_ws = workspace_flag("ws", "file-ws");
    let file = FileConfig {
        server: ServerSection {
            command: Some("sc".to_string()),
            args: vec![],
        },
        session: SessionSection {
            workspace: Some(file_ws),
        },
        ui: UiSection {
            echo_thoughts: Some(false),
            thoughts_collapsed: Some(false),
            tool_timeline_limit: Some(5),
            startup_animation: Some(false),
            startup_animation_ms: Some(750),
            notify_on_turn: Some(NotifyMode::Bell),
        },
        jobs: JobsSection {
            concurrency: Some(3),
        },
        mcp: McpSection {
            enabled: Some(false),
        },
    };
    let config = Config::resolve(cli, env_none, file, &cwd).unwrap();
    assert!(!config.echo_thoughts);
    assert!(!config.thoughts_collapsed);
    assert_eq!(config.tool_timeline_limit, 5);
    assert_eq!(config.jobs_concurrency, 3);
    assert!(!config.startup_animation);
    assert_eq!(config.startup_animation_ms, 750);
    assert!(!config.mcp_enabled);
    assert_eq!(config.notify_on_turn, NotifyMode::Bell);
}

#[test]
fn from_file_parses_toml() {
    let dir = fixtures::temp_dir("config-parse");
    let path = dir.join("config.toml");
    let ws = dir.join("some-workspace");
    let ws_str = ws.to_string_lossy().to_string().replace('\\', "\\\\");
    std::fs::write(
        &path,
        format!(
            "[server]\ncommand = \"my-agent\"\nargs = [\"--flag\", \"value\"]\n\n[session]\nworkspace = \"{ws_str}\"\n\n[ui]\necho_thoughts = false\nthoughts_collapsed = false\ntool_timeline_limit = 7\nstartup_animation = false\nstartup_animation_ms = 1200\n\n[jobs]\nconcurrency = 2\n"
        ),
    )
    .expect("write config");

    let cli = CliFlags {
        server_command: None,
        workspace: None,
    };
    let config = Config::from_file(cli, env_none, &dir, &path).unwrap();
    assert_eq!(
        config.server,
        ServerSpec::Structured {
            command: "my-agent".to_string(),
            args: vec!["--flag".to_string(), "value".to_string()],
        }
    );
    assert_eq!(config.workspace, ws);
    assert!(!config.echo_thoughts);
    assert!(!config.thoughts_collapsed);
    assert_eq!(config.tool_timeline_limit, 7);
    assert_eq!(config.jobs_concurrency, 2);
    assert!(!config.startup_animation);
    assert_eq!(config.startup_animation_ms, 1200);
}

#[test]
fn from_file_reports_parse_errors() {
    let dir = fixtures::temp_dir("config-parse-error");
    let path = dir.join("config.toml");
    std::fs::write(&path, "not valid toml [[[\n").expect("write config");

    let cli = CliFlags {
        server_command: None,
        workspace: None,
    };
    let err = Config::from_file(cli, env_none, &dir, &path).unwrap_err();
    assert!(
        matches!(err, ConfigError::Parse(_)),
        "expected a parse error, got: {err}"
    );
}

#[test]
fn from_file_missing_file_is_empty_config() {
    let dir = fixtures::temp_dir("config-missing");
    let path = dir.join("does-not-exist.toml");

    let cli = CliFlags {
        server_command: Some("cmd".to_string()),
        workspace: None,
    };
    let config = Config::from_file(cli, env_none, &dir, &path).unwrap();
    assert_eq!(config.workspace, dir); // default workspace = cwd
    assert!(config.echo_thoughts);
    assert!(config.thoughts_collapsed);
}

#[test]
fn load_obeys_snail_config_env_override() {
    let dir = fixtures::temp_dir("config-load");
    let path = dir.join("custom.toml");
    std::fs::write(&path, "[jobs]\nconcurrency = 4\n").expect("write config");

    let path_str = path.to_string_lossy().to_string();
    let env = env_some(map_from(&[("SNAIL_CONFIG", &path_str)]));
    let cli = CliFlags {
        server_command: Some("cmd".to_string()),
        workspace: None,
    };
    let config = Config::load(cli, env).unwrap();
    assert_eq!(config.jobs_concurrency, 4);
}
