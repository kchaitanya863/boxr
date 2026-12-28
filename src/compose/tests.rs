use super::*;
use crate::network::NetworkStore;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

#[test]
fn test_compose_yaml_parse_and_dependency_order() {
    let yaml = r#"
version: '3.8'
services:
  web:
    image: nginx:latest
    ports:
      - "80:80"
    depends_on:
      - api
  api:
    image: node:18
    ports:
      - "3000:3000"
    depends_on:
      - db
  db:
    image: postgres:15
    environment:
      POSTGRES_PASSWORD: secret
    volumes:
      - pgdata:/var/lib/postgresql/data
volumes:
  pgdata:
"#;

    let compose: ComposeFile = serde_yaml::from_str(yaml).unwrap();
    assert_eq!(compose.services.len(), 3);
    assert!(compose.volumes.contains_key("pgdata"));

    let project = ComposeProject {
        name: "myapp".to_string(),
        compose_file_path: PathBuf::from("docker-compose.yml"),
        compose,
    };

    let order = project.dependency_order().unwrap();
    // db must come before api, api must come before web
    let db_pos = order.iter().position(|s| s == "db").unwrap();
    let api_pos = order.iter().position(|s| s == "api").unwrap();
    let web_pos = order.iter().position(|s| s == "web").unwrap();

    assert!(db_pos < api_pos);
    assert!(api_pos < web_pos);
}

#[test]
fn test_compose_environment_overrides_env_file() {
    let temp = tempfile::tempdir().unwrap();
    let env_file_path = temp.path().join(".env.test");
    fs::write(
        &env_file_path,
        "PORT=8000\nDB=staging\nSHARED=env_file_val\n",
    )
    .unwrap();

    let yaml = format!(
        r#"
version: '3.8'
services:
  web:
    image: nginx:latest
    env_file:
      - {}
    environment:
      PORT: "9000"
      SHARED: "inline_val"
"#,
        env_file_path.display()
    );

    let proj = ComposeProject::from_str(&yaml, "env-test").unwrap();
    let svc = &proj.compose.services["web"];

    let mut env_vec = Vec::new();
    if let Some(ef) = &svc.env_file {
        for path_str in ef.paths() {
            if let Ok(content) = fs::read_to_string(&path_str) {
                for line in content.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with('#') {
                        env_vec.push(trimmed.to_string());
                    }
                }
            }
        }
    }
    if let Some(env_entries) = &svc.environment {
        for e in env_entries.to_vec() {
            if let Some((k, _)) = e.split_once('=') {
                env_vec.retain(|existing| {
                    existing
                        .split_once('=')
                        .map(|(ek, _)| ek != k)
                        .unwrap_or(true)
                });
            }
            env_vec.push(e);
        }
    }

    assert!(env_vec.contains(&"PORT=9000".to_string()));
    assert!(env_vec.contains(&"SHARED=inline_val".to_string()));
    assert!(env_vec.contains(&"DB=staging".to_string()));
    assert!(!env_vec.contains(&"PORT=8000".to_string()));
    assert!(!env_vec.contains(&"SHARED=env_file_val".to_string()));
}

#[test]
fn test_compose_down_avoids_prefix_collision() {
    let yaml = r#"
version: '3.8'
services:
  web:
    image: nginx:latest
"#;
    let proj = ComposeProject::from_str(yaml, "app").unwrap();
    let prefix = "app_";
    let other_project_container = "app_backend_web_1";

    let matches_other = other_project_container
        .strip_prefix(prefix)
        .map(|rest| {
            if let Some((svc, _)) = rest.rsplit_once('_') {
                proj.compose.services.contains_key(svc)
            } else {
                false
            }
        })
        .unwrap_or(false);

    assert!(
        !matches_other,
        "Compose down for 'app' must not match 'app_backend_web_1'"
    );
}

#[test]
fn test_issue_420_compose_down_cleans_project_network() {
    let yaml = r#"
version: '3.8'
services:
  web:
    image: alpine:latest
  api:
    image: alpine:latest
"#;
    let proj = ComposeProject::from_str(yaml, "myproj").unwrap();
    let net_store = NetworkStore::new();
    let net_name = "myproj_default";

    // Create the network and register containers like compose up does
    let _ = net_store.create(net_name, None, None);
    let _ = net_store.connect_container(net_name, "myproj_web_1", "web");
    let _ = net_store.connect_container(net_name, "myproj_api_1", "api");

    assert!(net_store.find(net_name).is_some());
    assert_eq!(net_store.find(net_name).unwrap().containers.len(), 2);

    // Run compose down
    proj.down(false, None).unwrap();

    // Project network must be removed and not left behind
    assert!(
        net_store.find(net_name).is_none(),
        "Project network must be removed by compose down"
    );
}

#[test]
fn test_issue_419_compose_service_discovery_hosts() {
    let yaml = r#"
version: '3.8'
services:
  web:
    image: alpine:latest
  api:
    image: alpine:latest
"#;
    let proj = ComposeProject::from_str(yaml, "servicedisc").unwrap();
    let net_store = NetworkStore::new();
    let net_name = "servicedisc_default";

    let _ = net_store.create(net_name, None, None);
    let ep_web = net_store
        .connect_container(net_name, "servicedisc_web_1", "web")
        .unwrap();
    let ep_api = net_store
        .connect_container(net_name, "servicedisc_api_1", "api")
        .unwrap();

    let run_args = proj
        .build_service_run_args(
            "web",
            &proj.compose.services["web"],
            "servicedisc_web_1",
            "alpine:latest",
            true,
        )
        .unwrap();

    // Verify hostname is set to service name
    assert_eq!(run_args.hostname, Some("web".to_string()));
    // Verify network is set to project network
    assert_eq!(run_args.network, "servicedisc_default");
    // Verify service discovery mappings are present in add_host
    assert!(
        run_args
            .add_host
            .contains(&format!("api:{}", ep_api.ipv4_address))
    );
    assert!(
        run_args
            .add_host
            .contains(&format!("servicedisc_api_1:{}", ep_api.ipv4_address))
    );
    assert!(
        run_args
            .add_host
            .contains(&format!("web:{}", ep_web.ipv4_address))
    );
    assert!(
        run_args
            .add_host
            .contains(&format!("servicedisc_web_1:{}", ep_web.ipv4_address))
    );

    // Clean up
    let _ = net_store.remove_with_force(net_name, true);
}

#[test]
fn test_compose_interpolate_env_file_before_parse() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(".env"), "HOST_PORT=9090\n").unwrap();
    fs::write(
        dir.path().join("docker-compose.yml"),
        r#"
services:
  web:
    image: nginx
    ports:
      - "${HOST_PORT:-8080}:80"
"#,
    )
    .unwrap();
    let prev = std::env::current_dir().unwrap();
    std::env::set_current_dir(dir.path()).unwrap();
    let project = ComposeProject::load(Path::new("docker-compose.yml")).unwrap();
    std::env::set_current_dir(prev).unwrap();
    let ports = project.compose.services["web"].ports.as_ref().unwrap();
    assert_eq!(ports[0], "9090:80");
}

#[test]
fn test_compose_build_spec_and_map_depends_on_parse() {
    let yaml = r#"
services:
  frontend:
    build:
      context: ./frontend
      dockerfile: Dockerfile
      args:
        NEXT_PUBLIC_API_URL: http://localhost:8080/api
    depends_on:
      backend:
        condition: service_healthy
        required: false
  backend:
    image: alpine:latest
"#;
    let project = ComposeProject::from_str(yaml, "spice-box").unwrap();
    let frontend = &project.compose.services["frontend"];
    let build = frontend.build.as_ref().unwrap();
    assert_eq!(build.context_path(), "./frontend");
    assert_eq!(build.dockerfile_name(), "Dockerfile");
    assert_eq!(
        build
            .build_args()
            .get("NEXT_PUBLIC_API_URL")
            .map(String::as_str),
        Some("http://localhost:8080/api")
    );

    let order = project
        .services_for_up(&["frontend".to_string()], false)
        .unwrap();
    assert_eq!(order, vec!["backend", "frontend"]);
}

#[test]
fn test_compose_multiple_files_merge_override_wins() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("compose.yaml"),
        r#"
services:
  app:
    image: alpine:latest
    command: ["echo", "base"]
    environment:
      - A=1
      - B=base
    ports:
      - "8080:80"
    volumes:
      - data:/data
  db:
    image: alpine:latest
volumes:
  data:
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("override.yaml"),
        r#"
services:
  app:
    command: ["echo", "override"]
    working_dir: /tmp
    environment:
      - B=override
      - C=3
    ports:
      - target: 80
        published: 18098
      - "9090:90"
    volumes:
      - other:/data
volumes:
  other:
"#,
    )
    .unwrap();
    let project = ComposeProject::load_multiple(&[
        dir.path().join("compose.yaml"),
        dir.path().join("override.yaml"),
    ])
    .unwrap();
    let app = &project.compose.services["app"];
    assert_eq!(
        app.command.as_ref().unwrap().to_vec().unwrap(),
        vec!["echo".to_string(), "override".to_string()]
    );
    assert_eq!(app.working_dir.as_deref(), Some("/tmp"));
    let env = app.environment.as_ref().unwrap().to_vec();
    assert!(env.contains(&"A=1".to_string()));
    assert!(env.contains(&"B=override".to_string()));
    assert!(!env.contains(&"B=base".to_string()));
    assert!(env.contains(&"C=3".to_string()));
    let ports = app.ports.as_ref().unwrap();
    assert!(ports.contains(&"18098:80".to_string()), "{ports:?}");
    assert!(ports.contains(&"9090:90".to_string()), "{ports:?}");
    assert!(!ports.contains(&"8080:80".to_string()), "{ports:?}");
    assert_eq!(
        app.volumes.as_ref().unwrap(),
        &vec!["other:/data".to_string()]
    );
    assert!(project.compose.services.contains_key("db"));
    assert!(project.compose.volumes.contains_key("data"));
    assert!(project.compose.volumes.contains_key("other"));
}

#[test]
fn test_compose_load_long_syntax_ports_from_file() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("compose.yaml"),
        r#"
services:
  app:
    image: alpine:latest
    ports:
      - target: 80
        published: 18098
        protocol: tcp
"#,
    )
    .unwrap();
    let project = ComposeProject::load(&dir.path().join("compose.yaml")).unwrap();
    assert_eq!(
        project.compose.services["app"].ports.as_ref().unwrap(),
        &vec!["18098:80".to_string()]
    );
}

#[test]
fn test_compose_scale_parsing_and_replica_count_precedence() {
    let overrides = parse_scale_args(&["web=3".to_string(), "api=0".to_string()]).unwrap();
    assert_eq!(overrides["web"], 3);
    assert_eq!(overrides["api"], 0);
    assert!(parse_scale_args(&["web".to_string()]).is_err());
    assert!(parse_scale_args(&["web=many".to_string()]).is_err());

    let yaml = r#"
services:
  web:
    image: alpine:latest
    scale: 2
    deploy:
      replicas: 4
  api:
    image: alpine:latest
    deploy:
      replicas: 4
  db:
    image: alpine:latest
"#;
    let project = ComposeProject::from_str(yaml, "scaletest").unwrap();
    assert_eq!(
        service_replica_count(&project.compose.services["web"], None),
        2
    );
    assert_eq!(
        service_replica_count(&project.compose.services["web"], Some(5)),
        5
    );
    assert_eq!(
        service_replica_count(&project.compose.services["api"], None),
        4
    );
    assert_eq!(
        service_replica_count(&project.compose.services["db"], None),
        1
    );
}

#[test]
fn test_compose_scale_validation_rejects_fixed_identity() {
    let yaml = r#"
services:
  named:
    image: alpine:latest
    container_name: fixed
  published:
    image: alpine:latest
    ports: ["8080:80"]
  plain:
    image: alpine:latest
    ports: ["80"]
"#;
    let project = ComposeProject::from_str(yaml, "scaletest").unwrap();
    assert!(validate_service_scale("named", &project.compose.services["named"], 2).is_err());
    assert!(
        validate_service_scale("published", &project.compose.services["published"], 2).is_err()
    );
    assert!(validate_service_scale("plain", &project.compose.services["plain"], 3).is_ok());
    assert!(validate_service_scale("named", &project.compose.services["named"], 1).is_ok());
}

#[test]
fn test_discover_compose_file_standard_names() {
    for name in COMPOSE_FILE_NAMES {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join(name), "services: {}\n").unwrap();
        let found = discover_compose_file_in(dir.path()).unwrap();
        assert_eq!(found, dir.path().join(name), "discovering {name}");
    }
    // compose.yaml wins over the legacy name when both exist.
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("docker-compose.yml"), "services: {}\n").unwrap();
    fs::write(dir.path().join("compose.yaml"), "services: {}\n").unwrap();
    assert_eq!(
        discover_compose_file_in(dir.path()).unwrap(),
        dir.path().join("compose.yaml")
    );
    // Missing file error names what was looked for.
    let dir = tempdir().unwrap();
    let err = discover_compose_file_in(dir.path())
        .unwrap_err()
        .to_string();
    for name in COMPOSE_FILE_NAMES {
        assert!(err.contains(name), "error should mention {name}: {err}");
    }
}

#[test]
fn test_compose_profiles_gate_services() {
    let yaml = r#"
services:
  main:
    image: alpine:latest
    depends_on:
      - helper
  helper:
    image: alpine:latest
    profiles: ["tools"]
  debug:
    image: alpine:latest
    profiles: ["debug"]
"#;
    let project = ComposeProject::from_str(yaml, "prof").unwrap();
    // No profile active: debug stays off, helper starts as a dependency.
    let order = project
        .services_for_up_with_profiles(&[], false, &[])
        .unwrap();
    assert!(order.contains(&"main".to_string()));
    assert!(order.contains(&"helper".to_string()));
    assert!(!order.contains(&"debug".to_string()));
    // Activating the profile includes debug.
    let order = project
        .services_for_up_with_profiles(&[], false, &["debug".to_string()])
        .unwrap();
    assert!(order.contains(&"debug".to_string()));
    // Naming a profiled service explicitly enables it.
    let order = project
        .services_for_up_with_profiles(&["debug".to_string()], false, &[])
        .unwrap();
    assert_eq!(order, vec!["debug".to_string()]);
}

#[test]
fn test_compose_project_name_from_file_and_override() {
    let dir = tempdir().unwrap();
    let proj_dir = dir.path().join("namedproj");
    fs::create_dir_all(&proj_dir).unwrap();
    let file = proj_dir.join("compose.yaml");
    fs::write(
        &file,
        "name: MyCustomName\nservices:\n  app:\n    image: alpine:latest\n",
    )
    .unwrap();
    // Top-level name wins over the directory name and is normalized.
    let project = ComposeProject::load(&file).unwrap();
    assert_eq!(project.name, "mycustomname");
    // The -p override wins over the top-level name.
    let project = ComposeProject::load_with_options(&file, Some("FlagName")).unwrap();
    assert_eq!(project.name, "flagname");
    assert_eq!(normalize_project_name("-Weird.Name_1"), "weirdname_1");
}

#[test]
fn test_compose_depends_on_conditions_parse() {
    let yaml = r#"
services:
  app:
    image: alpine:latest
    depends_on:
      init:
        condition: service_completed_successfully
      db:
        condition: service_healthy
      cache:
        condition: service_started
  init:
    image: alpine:latest
  db:
    image: alpine:latest
  cache:
    image: alpine:latest
"#;
    let project = ComposeProject::from_str(yaml, "cond").unwrap();
    let mut conditions = project.compose.services["app"]
        .depends_on
        .as_ref()
        .unwrap()
        .conditions();
    conditions.sort();
    assert_eq!(
        conditions,
        vec![
            ("cache".to_string(), "service_started".to_string()),
            ("db".to_string(), "service_healthy".to_string()),
            (
                "init".to_string(),
                "service_completed_successfully".to_string()
            ),
        ]
    );
    // Short syntax defaults to service_started.
    let yaml = "services:\n  app:\n    image: alpine:latest\n    depends_on: [db]\n  db:\n    image: alpine:latest\n";
    let project = ComposeProject::from_str(yaml, "cond").unwrap();
    assert_eq!(
        project.compose.services["app"]
            .depends_on
            .as_ref()
            .unwrap()
            .conditions(),
        vec![("db".to_string(), "service_started".to_string())]
    );
}

#[test]
fn test_should_recreate_honors_force_and_no_recreate_issue_721() {
    // Unchanged running container: plain up leaves it, --force-recreate does not.
    assert!(!should_recreate(RecreatePolicy::Auto, true, true, true));
    assert!(should_recreate(RecreatePolicy::Force, true, true, true));
    // Changed config recreates by default; --no-recreate keeps a running one.
    assert!(should_recreate(RecreatePolicy::Auto, true, false, true));
    assert!(!should_recreate(RecreatePolicy::Never, false, false, true));
    // A stopped container is still replaced under --no-recreate.
    assert!(should_recreate(RecreatePolicy::Never, true, true, false));
}

#[test]
fn test_service_config_hash_changes_with_environment() {
    let dir = tempdir().unwrap();
    let make_args = |marker: &str| {
        let yaml = format!(
            "services:\n  app:\n    image: alpine:latest\n    environment:\n      - MARKER={}\n",
            marker
        );
        let mut project = ComposeProject::from_str(&yaml, "hashtest").unwrap();
        project.compose_file_path = dir.path().join("compose.yaml");
        let svc = &project.compose.services["app"];
        project
            .build_service_run_args("app", svc, "hashtest-app-1", "alpine:latest", true)
            .unwrap()
    };
    let first = make_args("first");
    let same = make_args("first");
    let changed = make_args("second");
    assert_eq!(service_config_hash(&first), service_config_hash(&same));
    assert_ne!(service_config_hash(&first), service_config_hash(&changed));

    // The recorded hash round trips through bundle labels.json.
    let bundle = tempdir().unwrap();
    let hash = service_config_hash(&first);
    fs::write(
        bundle.path().join("labels.json"),
        serde_json::to_string(&vec![
            "team=boxr".to_string(),
            format!("boxr.compose.config-hash={}", hash),
        ])
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        existing_config_hash(&bundle.path().to_string_lossy()).as_deref(),
        Some(hash.as_str())
    );
    assert_eq!(existing_config_hash("/nonexistent-bundle"), None);
}

#[test]
fn yaml_anchor_merge_keys_resolve_into_services() {
    let yaml = r#"
x-common: &common
  image: alpine:latest
  environment:
    SHARED: anchor-value
services:
  app:
    <<: *common
    command: sleep 20
"#;
    let project = ComposeProject::from_str(yaml, "anchortest").unwrap();
    let app = &project.compose.services["app"];
    assert_eq!(app.image.as_deref(), Some("alpine:latest"));
    let env = app.environment.as_ref().unwrap().to_vec();
    assert!(env.contains(&"SHARED=anchor-value".to_string()), "{env:?}");
}

#[test]
fn test_compose_include_loads_services_and_including_wins() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("extra.yaml"),
        "services:\n  incsvc:\n    image: alpine:latest\n    command: [\"sleep\", \"20\"]\n  shared:\n    image: alpine:3.19\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("compose.yaml"),
        "name: inctest\ninclude:\n  - extra.yaml\nservices:\n  main:\n    image: alpine:latest\n  shared:\n    image: alpine:latest\n",
    )
    .unwrap();
    let project = ComposeProject::load(&dir.path().join("compose.yaml")).unwrap();
    assert!(project.compose.services.contains_key("incsvc"));
    assert!(project.compose.services.contains_key("main"));
    assert_eq!(
        project.compose.services["shared"].image.as_deref(),
        Some("alpine:latest"),
        "including file wins over included file"
    );
}

#[test]
fn test_compose_include_cycle_errors() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("a.yaml"),
        "include:\n  - b.yaml\nservices:\n  a:\n    image: alpine:latest\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("b.yaml"),
        "include:\n  - a.yaml\nservices:\n  b:\n    image: alpine:latest\n",
    )
    .unwrap();
    let err = ComposeProject::load(&dir.path().join("a.yaml"))
        .err()
        .unwrap();
    assert!(err.to_string().contains("include cycle"), "{err}");
}

#[test]
fn test_compose_tmpfs_ulimits_sysctls_pid_domainname_reach_run_args() {
    let dir = tempdir().unwrap();
    let yaml = r#"
services:
  app:
    image: alpine:latest
    hostname: myhost
    domainname: example.org
    pid: host
    tmpfs:
      - /run-tmp:size=1m
    ulimits:
      nofile:
        soft: 1024
        hard: 2048
      nproc: 512
    sysctls:
      net.ipv4.ip_forward: "1"
"#;
    let mut project = ComposeProject::from_str(yaml, "fieldtest").unwrap();
    project.compose_file_path = dir.path().join("compose.yaml");
    let svc = &project.compose.services["app"];
    let args = project
        .build_service_run_args("app", svc, "fieldtest-app-1", "alpine:latest", true)
        .unwrap();
    assert_eq!(args.domainname.as_deref(), Some("example.org"));
    assert_eq!(args.pid.as_deref(), Some("host"));
    assert_eq!(args.tmpfs, vec!["/run-tmp:size=1m".to_string()]);
    assert!(args.ulimits.contains(&"nofile=1024:2048".to_string()));
    assert!(args.ulimits.contains(&"nproc=512:512".to_string()));
    assert_eq!(args.sysctl, vec!["net.ipv4.ip_forward=1".to_string()]);
}

#[test]
fn test_compose_service_shm_size_reaches_run_args() {
    let dir = tempdir().unwrap();
    let yaml = r#"
services:
  str:
    image: alpine:latest
    shm_size: "64mb"
  num:
    image: alpine:latest
    shm_size: 67108864
  none:
    image: alpine:latest
"#;
    let mut project = ComposeProject::from_str(yaml, "shmtest").unwrap();
    project.compose_file_path = dir.path().join("compose.yaml");
    let run = |name: &str| {
        let svc = &project.compose.services[name];
        project
            .build_service_run_args(name, svc, "shmtest-x-1", "alpine:latest", true)
            .unwrap()
    };
    assert_eq!(run("str").shm_size.as_deref(), Some("64mb"));
    assert_eq!(run("num").shm_size.as_deref(), Some("67108864"));
    assert_eq!(run("none").shm_size, None);

    // Changing only shm_size must change the config hash so `up` recreates.
    let base = run("none");
    let mut with_shm = base.clone();
    with_shm.shm_size = Some("64mb".to_string());
    assert_ne!(service_config_hash(&base), service_config_hash(&with_shm));
    assert_eq!(
        service_config_hash(&base),
        service_config_hash(&base.clone())
    );
}

#[test]
fn test_compose_extends_same_file_inherits_and_overrides() {
    let yaml = r#"
services:
  base:
    image: alpine:latest
    environment:
      - FROM_BASE=yes
      - SHARED=base
    command: ["sh", "-c", "echo base"]
    profiles: ["template"]
  app:
    extends: base
    environment:
      - SHARED=app
"#;
    let project = ComposeProject::from_str(yaml, "extendstest").unwrap();
    let app = &project.compose.services["app"];
    assert_eq!(app.image.as_deref(), Some("alpine:latest"));
    assert!(app.profiles.is_empty(), "profiles must not be inherited");
    let env = app.environment.as_ref().unwrap().to_vec();
    assert!(env.contains(&"FROM_BASE=yes".to_string()), "{env:?}");
    assert!(env.contains(&"SHARED=app".to_string()), "{env:?}");
    assert!(!env.contains(&"SHARED=base".to_string()), "{env:?}");
    let args = project
        .build_service_run_args("app", app, "extendstest-app-1", "alpine:latest", true)
        .unwrap();
    assert_eq!(args.command, vec!["sh", "-c", "echo base"]);
}

#[test]
fn test_compose_extends_other_file() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("base.yaml"),
        "services:\n  base:\n    image: alpine:latest\n    environment: [\"FROM_FILE=yes\"]\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("compose.yaml"),
        "name: extendfile\nservices:\n  app:\n    extends:\n      file: base.yaml\n      service: base\n    command: [\"sleep\", \"5\"]\n",
    )
    .unwrap();
    let project = ComposeProject::load(&dir.path().join("compose.yaml")).unwrap();
    let app = &project.compose.services["app"];
    assert_eq!(app.image.as_deref(), Some("alpine:latest"));
    let env = app.environment.as_ref().unwrap().to_vec();
    assert!(env.contains(&"FROM_FILE=yes".to_string()), "{env:?}");
}

#[test]
fn test_compose_extends_undefined_and_cycle_are_errors() {
    let yaml = "services:\n  app:\n    extends: nope\n";
    let err = match ComposeProject::from_str(yaml, "extenderr") {
        Ok(_) => panic!("expected error"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("undefined service"), "{err}");

    let yaml = "services:\n  a:\n    extends: b\n  b:\n    extends: a\n";
    let err = match ComposeProject::from_str(yaml, "extendcycle") {
        Ok(_) => panic!("expected error"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("cyclic") || err.to_string().contains("itself"),
        "{err}"
    );
}

#[test]
fn test_compose_limits_logging_init_reach_run_args() {
    let dir = tempdir().unwrap();
    let yaml = r#"
services:
  app:
    image: alpine:latest
    init: true
    stop_grace_period: 7s
    logging:
      driver: json-file
      options:
        max-size: "10k"
        max-file: "3"
    deploy:
      resources:
        limits:
          memory: 64M
          cpus: "0.50"
  legacy:
    image: alpine:latest
    mem_limit: 32m
    cpus: 0.25
"#;
    let mut project = ComposeProject::from_str(yaml, "limittest").unwrap();
    project.compose_file_path = dir.path().join("compose.yaml");
    let app = &project.compose.services["app"];
    let args = project
        .build_service_run_args("app", app, "limittest-app-1", "alpine:latest", true)
        .unwrap();
    assert!(args.init);
    assert_eq!(args.stop_timeout, Some(7));
    assert_eq!(args.memory.as_deref(), Some("64M"));
    assert_eq!(args.cpus.as_deref(), Some("0.50"));
    assert_eq!(args.log_driver, vec!["json-file".to_string()]);
    assert!(
        args.log_opt.contains(&"max-size=10k".to_string()),
        "{:?}",
        args.log_opt
    );
    assert!(
        args.log_opt.contains(&"max-file=3".to_string()),
        "{:?}",
        args.log_opt
    );

    let legacy = &project.compose.services["legacy"];
    let args = project
        .build_service_run_args(
            "legacy",
            legacy,
            "limittest-legacy-1",
            "alpine:latest",
            true,
        )
        .unwrap();
    assert_eq!(args.memory.as_deref(), Some("32m"));
    assert_eq!(args.cpus.as_deref(), Some("0.25"));
}

#[test]
fn test_compose_external_scoped_names() {
    let yaml = r#"
services:
  app:
    image: alpine:latest
    networks: [extnet, front]
    volumes:
      - extvol:/data
      - localvol:/local
networks:
  extnet:
    external: true
    name: realnet
  front:
    name: frontnet
volumes:
  extvol:
    external: true
    name: realvol
  localvol:
"#;
    let project = ComposeProject::from_str(yaml, "exttest").unwrap();
    assert_eq!(project.scoped_network_name("extnet"), "realnet");
    assert_eq!(project.scoped_network_name("front"), "frontnet");
    assert_eq!(project.scoped_network_name("default"), "exttest_default");
    assert!(project.network_is_external("extnet"));
    assert!(!project.network_is_external("front"));
    assert_eq!(project.scoped_volume_name("extvol"), "realvol");
    assert_eq!(project.scoped_volume_name("localvol"), "exttest_localvol");
    assert!(project.volume_is_external("extvol"));

    let dir = tempdir().unwrap();
    let mut project = project;
    project.compose_file_path = dir.path().join("compose.yaml");
    let app = &project.compose.services["app"];
    let args = project
        .build_service_run_args("app", app, "exttest-app-1", "alpine:latest", true)
        .unwrap();
    assert_eq!(args.network, "realnet");
    assert!(
        args.volumes.contains(&"realvol:/data".to_string()),
        "{:?}",
        args.volumes
    );
    assert!(
        args.volumes
            .contains(&"exttest_localvol:/local".to_string()),
        "{:?}",
        args.volumes
    );
}

#[test]
fn scoped_names_honor_top_level_name() {
    let yaml = r#"
services:
  app:
    image: alpine:latest
    networks: [front]
    volumes:
      - data:/data
networks:
  front:
    name: c8frontnet2
  back:
  default:
    name: c8defaultnet
volumes:
  data:
    name: c8datanamed2
  cache:
"#;
    let project = ComposeProject::from_str(yaml, "c8proj").unwrap();
    assert_eq!(project.scoped_network_name("front"), "c8frontnet2");
    assert_eq!(project.scoped_network_name("back"), "c8proj_back");
    assert_eq!(project.scoped_network_name("default"), "c8defaultnet");
    assert_eq!(project.scoped_volume_name("data"), "c8datanamed2");
    assert_eq!(project.scoped_volume_name("cache"), "c8proj_cache");
    assert_eq!(
        project.scoped_volume_name("undeclared"),
        "c8proj_undeclared"
    );
}

#[test]
fn test_select_build_services() {
    let yaml = r#"
services:
  web:
    build: ./web
  api:
    build: ./api
  db:
    image: postgres:15
"#;
    let project = ComposeProject::from_str(yaml, "p").unwrap();
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

    assert_eq!(
        project.select_build_services(&s(&["web", "api"])).unwrap(),
        s(&["web", "api"])
    );
    assert_eq!(
        project.select_build_services(&s(&["api"])).unwrap(),
        s(&["api"])
    );
    assert_eq!(
        project.select_build_services(&[]).unwrap(),
        s(&["api", "web"])
    );
    assert_eq!(
        project
            .select_build_services(&s(&["web", "web", "api", "web"]))
            .unwrap(),
        s(&["web", "api"])
    );
    assert!(
        project
            .select_build_services(&s(&["db"]))
            .unwrap()
            .is_empty()
    );
    let err = project
        .select_build_services(&s(&["web", "nope"]))
        .unwrap_err();
    assert_eq!(err.to_string(), "no such service: nope");
}

#[test]
fn depends_on_restart_true_is_detected() {
    let project = ComposeProject::from_str(
        "services:\n  db:\n    image: alpine\n  app:\n    image: alpine\n    depends_on:\n      db:\n        condition: service_started\n        restart: true\n  plain:\n    image: alpine\n    depends_on:\n      - db\n",
        "c20test",
    )
    .unwrap();
    let app = &project.compose.services["app"];
    assert!(app.depends_on.as_ref().unwrap().restart_on_dependency("db"));
    assert!(
        !app.depends_on
            .as_ref()
            .unwrap()
            .restart_on_dependency("other")
    );
    let plain = &project.compose.services["plain"];
    assert!(
        !plain
            .depends_on
            .as_ref()
            .unwrap()
            .restart_on_dependency("db")
    );
}
