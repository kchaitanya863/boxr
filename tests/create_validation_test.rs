use boxr::cli::RunArgs;
use boxr::cli::usage_errors::ValidationError;
use boxr::oci::image::{ExecutionConfig, ImageConfig};
use boxr::storage::{ContainerStatus, ContainerStore, ImageRecord, ImageStore};
use chrono::Utc;
use std::fs;
use std::path::Path;
use std::process::Command;

fn home_with_image() -> tempfile::TempDir {
    let home = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
    let rootfs = home.path().join("images/fixture/rootfs");
    fs::create_dir_all(rootfs.join("bin")).unwrap();
    ImageStore::with_home(home.path().to_path_buf())
        .add(ImageRecord {
            id: "0123456789abcdef".to_string(),
            reference: "validation-fixture".to_string(),
            tag: "latest".to_string(),
            registry: "docker.io".to_string(),
            manifest_digest: "sha256:0123456789abcdef".to_string(),
            config_digest: "sha256:0123456789abcdef".to_string(),
            size_bytes: 0,
            created_at: Utc::now(),
            rootfs_path: rootfs.to_string_lossy().into_owned(),
            config: ImageConfig {
                architecture: std::env::consts::ARCH.to_string(),
                os: "linux".to_string(),
                config: Some(ExecutionConfig {
                    cmd: Some(vec!["missing-validation-command".to_string()]),
                    env: Some(vec!["PATH=/bin".to_string()]),
                    ..Default::default()
                }),
                rootfs: None,
                history: Vec::new(),
            },
        })
        .unwrap();
    home
}

fn args() -> RunArgs {
    RunArgs {
        image: "validation-fixture:latest".to_string(),
        pull: Some("never".to_string()),
        ..Default::default()
    }
}

async fn create_error(args: RunArgs, home: &Path, expected: &str) {
    let error = boxr::create_only_container_with_home(args, Some(home))
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<ValidationError>().unwrap().exit_code(),
        125,
        "{error:#}"
    );
    assert!(error.to_string().contains(expected), "{error:#}");
}

#[tokio::test]
async fn create_validation_returns_errors_in_process() {
    let home = home_with_image();
    for (options, expected) in [
        (
            RunArgs {
                cpus: Some("1".to_string()),
                cpu_period: Some(1000),
                ..args()
            },
            "--cpu-period and --cpus cannot be set together",
        ),
        (
            RunArgs {
                volumes: vec!["/one:/data".to_string(), "/two:/data".to_string()],
                ..args()
            },
            "/data: duplicate mount destination",
        ),
        (
            RunArgs {
                init_ctr: Some("once".to_string()),
                ..args()
            },
            "must specify pod value with init-ctr",
        ),
        (
            RunArgs {
                image: "unsupported://image".to_string(),
                ..args()
            },
            "invalid source name",
        ),
        (
            RunArgs {
                image: "uncached-validation-fixture".to_string(),
                ..args()
            },
            "image not known",
        ),
        (
            RunArgs {
                name: Some("invalid name".to_string()),
                ..args()
            },
            "Invalid container name",
        ),
        (
            RunArgs {
                mount: vec!["type=bind,source=.".to_string()],
                ..args()
            },
            "must set volume destination",
        ),
        (
            RunArgs {
                volumes: vec!["fixture:".to_string()],
                ..args()
            },
            "container directory cannot be empty",
        ),
        (
            RunArgs {
                log_driver: vec!["invalid-driver".to_string()],
                ..args()
            },
            "invalid log driver",
        ),
        (
            RunArgs {
                env_merge: vec!["invalid".to_string()],
                ..args()
            },
            "invalid env-merge",
        ),
        (
            RunArgs {
                secret: vec!["source=unused,uid=invalid".to_string()],
                ..args()
            },
            "option uid=invalid invalid: parsing secret",
        ),
        (
            RunArgs {
                seccomp_policy: Some("invalid".to_string()),
                ..args()
            },
            "invalid seccomp policy",
        ),
    ] {
        create_error(options, home.path(), expected).await;
    }

    let error = boxr::create_only_container_with_home(
        RunArgs {
            user: Some("missing-validation-user".to_string()),
            ..args()
        },
        Some(home.path()),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<ValidationError>().unwrap().exit_code(),
        126,
        "{error:#}"
    );

    let store = ImageStore::with_home(home.path().to_path_buf());
    let mut image = store.find("validation-fixture:latest").unwrap();
    image.config.config.as_mut().unwrap().env = Some(vec!["invalid".to_string()]);
    store.add(image).unwrap();
    create_error(args(), home.path(), "invalid image env variable").await;
}

#[tokio::test]
async fn start_validation_returns_error_and_records_exit() {
    let home = home_with_image();
    let id = boxr::create_only_container_with_home(args(), Some(home.path()))
        .await
        .unwrap();
    let error = boxr::start_container_with_home(&id, Some(home.path()), false)
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<ValidationError>().unwrap().exit_code(),
        125,
        "{error:#}"
    );
    assert!(error.to_string().contains("executable file not found"));
    let record = ContainerStore::with_home(home.path().to_path_buf())
        .find(&id)
        .unwrap();
    assert!(matches!(record.status, ContainerStatus::Exited(127)));
    assert_eq!(
        fs::read_to_string(Path::new(&record.bundle_path).join("boxr-exitcode")).unwrap(),
        "127"
    );
    create_error(
        RunArgs {
            name: Some(record.name),
            ..args()
        },
        home.path(),
        "already in use",
    )
    .await;

    let output = Command::new(env!("CARGO_BIN_EXE_boxr"))
        .env("BOXR_HOME", home.path())
        .args(["start", &id])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("executable file not found"),
        "{output:?}"
    );
}

#[test]
fn cli_create_validation_keeps_usage_exit_status() {
    let home = home_with_image();
    for (options, message, status) in [
        (
            vec!["--cpus", "1", "--cpu-period", "1000"],
            "--cpu-period and --cpus cannot be set together",
            125,
        ),
        (
            vec!["--log-driver", "invalid-driver"],
            "invalid log driver",
            125,
        ),
        (
            vec!["--user", "missing-validation-user"],
            "unable to find user",
            126,
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_boxr"))
            .env("BOXR_HOME", home.path())
            .arg("create")
            .args(options)
            .args(["--pull", "never", "validation-fixture:latest"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(status), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{output:?}"
        );
    }
}
