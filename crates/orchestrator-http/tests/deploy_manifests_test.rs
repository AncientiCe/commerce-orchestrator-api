//! The shipped Kubernetes manifests are part of the product: if they describe a
//! world the binary no longer runs in, "plug and deploy" is a lie. These tests
//! hold the manifests to the same contract `config.rs` enforces at startup.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_norway::Value;

fn deploy_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("deploy")
}

fn manifest(name: &str) -> Value {
    let path = deploy_dir().join("kubernetes").join(name);
    let raw =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {}", path.display(), e));
    serde_norway::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {}", path.display(), e))
}

fn pod_spec(workload: &Value) -> &Value {
    &workload["spec"]["template"]["spec"]
}

fn container(workload: &Value, name: &str) -> Value {
    pod_spec(workload)["containers"]
        .as_sequence()
        .expect("containers")
        .iter()
        .find(|c| c["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("container {} not found", name))
        .clone()
}

fn env_from_names(container: &Value) -> Vec<String> {
    container["envFrom"]
        .as_sequence()
        .expect("envFrom")
        .iter()
        .filter_map(|source| {
            source["configMapRef"]["name"]
                .as_str()
                .or_else(|| source["secretRef"]["name"].as_str())
                .map(str::to_string)
        })
        .collect()
}

/// Where the release workflow publishes the server image.
const PUBLISHED_IMAGE: &str = "ghcr.io/ancientice/commerce-orchestrator-api";

fn release_image() -> String {
    format!("{}:{}", PUBLISHED_IMAGE, env!("CARGO_PKG_VERSION"))
}

fn repo_file(relative: &str) -> String {
    let path = deploy_dir().join("..").join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {}", path.display(), e))
}

/// Every tag the text pins on the published image, in order of appearance.
fn pinned_image_tags(text: &str) -> Vec<String> {
    let prefix = format!("{}:", PUBLISHED_IMAGE);
    text.match_indices(&prefix)
        .map(|(at, _)| {
            text[at + prefix.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
                .collect()
        })
        .collect()
}

/// The install docs tell people which image to run. A stale tag there sends
/// them to an old release, so every pinned tag must be the workspace version.
#[test]
fn install_docs_pin_the_published_release_image() {
    let version = env!("CARGO_PKG_VERSION");
    for doc in [
        "README.md",
        "deploy/README.md",
        "docs/plug-and-deploy.md",
        "website/public/index.html",
    ] {
        let text = repo_file(doc);
        assert!(
            !text.contains("your-registry/"),
            "{doc} still points at a placeholder registry; the image is published to {PUBLISHED_IMAGE}"
        );
        let tags = pinned_image_tags(&text);
        assert!(
            !tags.is_empty(),
            "{doc} must show how to run {PUBLISHED_IMAGE}"
        );
        for tag in tags {
            assert_eq!(
                tag, version,
                "{doc} pins {PUBLISHED_IMAGE}:{tag}; it must track the workspace version"
            );
        }
    }
}

#[test]
fn deployment_runs_the_current_release_image() {
    let deployment = manifest("deployment.yaml");
    let image = container(&deployment, "orchestrator-server")["image"]
        .as_str()
        .expect("image")
        .to_string();
    assert_eq!(
        image,
        release_image(),
        "deployment image tag must track the workspace version"
    );
}

#[test]
fn deployment_reads_state_from_postgres_not_a_mounted_volume() {
    let deployment = manifest("deployment.yaml");
    let server = container(&deployment, "orchestrator-server");

    for volume in pod_spec(&deployment)["volumes"]
        .as_sequence()
        .into_iter()
        .flatten()
    {
        assert!(
            volume["persistentVolumeClaim"].is_null(),
            "production state lives in Postgres; no PVC should back the pod"
        );
    }
    for mount in server["volumeMounts"].as_sequence().into_iter().flatten() {
        assert_ne!(
            mount["mountPath"].as_str(),
            Some("/data"),
            "/data was the file-backed persistence path and is no longer read"
        );
    }
    assert!(
        !deploy_dir().join("kubernetes").join("pvc.yaml").exists(),
        "pvc.yaml describes the retired file-backed persistence contract"
    );

    let sources = env_from_names(&server);
    assert!(sources.contains(&"orchestrator-api".to_string()));
    assert!(sources.contains(&"orchestrator-api-secret".to_string()));
}

#[test]
fn config_and_secret_carry_the_postgres_contract() {
    let configmap = manifest("configmap.yaml");
    let data = configmap["data"].as_mapping().expect("configmap data");
    assert!(
        !data.contains_key(Value::from("PERSISTENCE_PATH")),
        "PERSISTENCE_PATH is ignored in production and misleads operators"
    );

    let secret = manifest("secret.yaml");
    let secret_data = secret["stringData"].as_mapping().expect("secret data");
    assert!(
        secret_data.contains_key(Value::from("DATABASE_URL")),
        "DATABASE_URL is required in production and carries credentials"
    );
    for required in ["UCP_SIGNING_KEY_ID", "UCP_SIGNING_KEY"] {
        assert!(
            secret_data.contains_key(Value::from(required)),
            "{} is required in production since v0.9.0",
            required
        );
    }
}

#[test]
fn deployment_and_autoscaler_allow_multiple_replicas() {
    let deployment = manifest("deployment.yaml");
    let replicas = deployment["spec"]["replicas"].as_u64().expect("replicas");
    assert!(
        replicas >= 2,
        "Postgres persistence and SKIP LOCKED dequeue make multi-replica safe; got {}",
        replicas
    );

    let hpa = manifest("hpa.yaml");
    let min_replicas = hpa["spec"]["minReplicas"].as_u64().expect("minReplicas");
    assert!(
        min_replicas >= 2,
        "autoscaler must not scale below the deployment's baseline; got {}",
        min_replicas
    );

    let pdb = manifest("pdb.yaml");
    assert!(
        pdb["spec"]["minAvailable"].as_u64().expect("minAvailable") >= 2,
        "a single available replica during disruption defeats multi-replica availability"
    );
}

#[test]
fn migration_job_runs_the_release_image_in_migrate_only_mode() {
    let job = manifest("job-migrate.yaml");
    assert_eq!(job["kind"].as_str(), Some("Job"));

    let migrate = container(&job, "migrate");
    assert_eq!(
        migrate["image"].as_str().expect("image"),
        release_image(),
        "migrations must run the same binary as the servers they migrate for"
    );

    let args: Vec<&str> = migrate["args"]
        .as_sequence()
        .expect("args")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        args.contains(&"--migrate"),
        "the job must run the migrate-only entrypoint, got {:?}",
        args
    );

    assert_eq!(
        pod_spec(&job)["restartPolicy"].as_str(),
        Some("Never"),
        "a failed migration should surface, not restart in place"
    );
    assert!(
        job["spec"]["backoffLimit"].as_u64().is_some(),
        "bound the retries so a broken migration fails the rollout"
    );

    let sources = env_from_names(&migrate);
    assert!(
        sources.contains(&"orchestrator-api-secret".to_string()),
        "the job needs DATABASE_URL from the same secret as the deployment"
    );
}

#[test]
fn service_monitor_scrapes_the_orchestrator_metrics_endpoint() {
    let monitor = manifest("servicemonitor.yaml");
    assert_eq!(monitor["kind"].as_str(), Some("ServiceMonitor"));
    assert_eq!(
        monitor["spec"]["selector"]["matchLabels"]["app"].as_str(),
        Some("orchestrator-api"),
        "the monitor must select the orchestrator Service"
    );

    let endpoint = monitor["spec"]["endpoints"]
        .as_sequence()
        .expect("endpoints")
        .first()
        .expect("at least one endpoint")
        .clone();
    assert_eq!(endpoint["port"].as_str(), Some("http"));
    assert_eq!(
        endpoint["path"].as_str(),
        Some("/metrics"),
        "metrics are exposed on the same port as the API"
    );
}

#[test]
fn grafana_dashboard_only_charts_metrics_the_orchestrator_actually_exports() {
    let path = deploy_dir()
        .join("grafana")
        .join("orchestrator-dashboard.json");
    let raw =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {}", path.display(), e));
    let dashboard: serde_json::Value =
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {}", path.display(), e));

    let panels = dashboard["panels"].as_array().expect("panels");
    assert!(
        !panels.is_empty(),
        "a dashboard with no panels helps nobody"
    );

    seed_every_metric_family();
    let exported = exported_sample_names();
    let charted = charted_metric_names(&dashboard);
    assert!(
        !charted.is_empty(),
        "dashboard panels must contain PromQL targets"
    );

    for name in &charted {
        assert!(
            exported.contains(name),
            "dashboard charts {} which /metrics never exposes; exported: {:?}",
            name,
            exported
        );
    }
    for required in [
        "orchestrator_queue_depth",
        "orchestrator_provider_circuit_state",
    ] {
        assert!(
            charted.contains(required),
            "the starter dashboard must chart {}",
            required
        );
    }
}

/// Touch every metric family so the exposition lists them all.
fn seed_every_metric_family() {
    orchestrator_observability::incr("deploy_manifest_test");
    orchestrator_observability::observe_provider_http_call("GET", "catalog", "200", 0.01);
    orchestrator_observability::observe_operation("get_cart", "ok", 0.01);
    orchestrator_observability::set_provider_circuit_state("catalog", 0);
    orchestrator_observability::set_queue_depth("outbox", 0);
    orchestrator_observability::observe_delivery_attempts("outbox_delivery", "ok", 1);
}

fn exported_sample_names() -> BTreeSet<String> {
    let text = orchestrator_observability::render_prometheus().expect("render metrics");
    text.lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .filter_map(|line| line.split(['{', ' ']).next())
        .map(|name| {
            name.strip_suffix("_bucket")
                .or_else(|| name.strip_suffix("_sum"))
                .or_else(|| name.strip_suffix("_count"))
                .unwrap_or(name)
                .to_string()
        })
        .collect()
}

fn charted_metric_names(dashboard: &serde_json::Value) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for panel in dashboard["panels"].as_array().into_iter().flatten() {
        for target in panel["targets"].as_array().into_iter().flatten() {
            let Some(expr) = target["expr"].as_str() else {
                continue;
            };
            for token in expr.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
                if let Some(metric) = token.strip_prefix("orchestrator_") {
                    let full = format!("orchestrator_{}", metric);
                    names.insert(
                        full.strip_suffix("_bucket")
                            .or_else(|| full.strip_suffix("_sum"))
                            .or_else(|| full.strip_suffix("_count"))
                            .unwrap_or(&full)
                            .to_string(),
                    );
                }
            }
        }
    }
    names
}

fn version_tuple(version: &str) -> (u32, u32) {
    let mut parts = version
        .split('.')
        .map(|p| p.parse::<u32>().expect("numeric version"));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

/// The release image is built with whatever Rust the Dockerfile pins, not the
/// toolchain CI tests with. A lockfile bump that raises the minimum Rust passed
/// every test and still broke the image build, so the two are tied together here.
#[test]
fn the_docker_builder_meets_the_workspace_rust_version() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..");
    let cargo = std::fs::read_to_string(root.join("Cargo.toml")).expect("Cargo.toml");
    let declared = cargo
        .lines()
        .find_map(|line| {
            line.trim().strip_prefix("rust-version").map(|rest| {
                rest.trim_start_matches([' ', '='])
                    .trim_matches('"')
                    .to_string()
            })
        })
        .expect("workspace declares rust-version");

    let dockerfile = std::fs::read_to_string(root.join("Dockerfile")).expect("Dockerfile");
    let builder = dockerfile
        .lines()
        .find_map(|line| line.trim().strip_prefix("FROM rust:"))
        .expect("builder stage uses the rust image");
    let image = builder.split(['-', ' ']).next().unwrap();

    assert!(
        version_tuple(image) >= version_tuple(&declared),
        "Dockerfile builds with rust:{image} but the workspace needs Rust {declared}"
    );
}

fn helm_file(name: &str) -> Value {
    let path = deploy_dir()
        .join("helm")
        .join("commerce-orchestrator")
        .join(name);
    let raw =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {}", path.display(), e));
    serde_norway::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {}", path.display(), e))
}

/// The chart installs the release it ships with: its appVersion is the default
/// image tag, so it moves with the workspace version like every other pin.
#[test]
fn helm_chart_installs_the_current_release_image() {
    let chart = helm_file("Chart.yaml");
    assert_eq!(
        chart["appVersion"].as_str(),
        Some(env!("CARGO_PKG_VERSION")),
        "Chart.yaml appVersion must track the workspace version"
    );
    assert_eq!(chart["apiVersion"].as_str(), Some("v2"));

    let values = helm_file("values.yaml");
    assert_eq!(
        values["image"]["repository"].as_str(),
        Some(PUBLISHED_IMAGE),
        "the chart pulls the published image by default"
    );
    assert_eq!(
        values["image"]["tag"].as_str(),
        Some(""),
        "an empty tag falls back to appVersion, so there is one pin to bump"
    );
}

/// The chart defaults keep the same availability guarantees as the manifests.
#[test]
fn helm_chart_defaults_match_the_manifest_topology() {
    let values = helm_file("values.yaml");
    let deployment = manifest("deployment.yaml");
    let hpa = manifest("hpa.yaml");
    let pdb = manifest("pdb.yaml");

    assert_eq!(values["replicaCount"], deployment["spec"]["replicas"]);
    assert_eq!(
        values["autoscaling"]["minReplicas"],
        hpa["spec"]["minReplicas"]
    );
    assert_eq!(
        values["autoscaling"]["maxReplicas"],
        hpa["spec"]["maxReplicas"]
    );
    assert_eq!(
        values["podDisruptionBudget"]["minAvailable"],
        pdb["spec"]["minAvailable"]
    );

    let config = manifest("configmap.yaml");
    for provider in ["catalog", "pricing", "tax", "geo", "payment", "receipt"] {
        let key = format!("{}_BASE_URL", provider.to_uppercase());
        assert_eq!(
            values["providers"][provider].as_str(),
            config["data"][key.as_str()].as_str(),
            "values.providers.{provider} must default to the manifest's {key}"
        );
    }

    let migration = values["migration"]["enabled"].as_bool();
    assert_eq!(migration, Some(true), "run migrations as a hook by default");
}

/// server.json is the MCP registry listing. The registry verifies the OCI image
/// by its `io.modelcontextprotocol.server.name` label, which the image workflow
/// sets, so the name, the label and the pinned image must all agree.
#[test]
fn mcp_registry_listing_matches_the_published_image() {
    let listing: serde_json::Value =
        serde_json::from_str(&repo_file("server.json")).expect("server.json parses");

    assert_eq!(listing["version"].as_str(), Some(env!("CARGO_PKG_VERSION")));
    let name = listing["name"].as_str().expect("name");
    assert!(
        listing["description"].as_str().expect("description").len() <= 100,
        "the registry rejects descriptions over 100 characters"
    );

    let package = listing["packages"]
        .as_array()
        .expect("packages")
        .iter()
        .find(|p| p["registryType"].as_str() == Some("oci"))
        .expect("an OCI package");
    assert_eq!(
        package["identifier"].as_str(),
        Some(release_image().as_str())
    );
    assert_eq!(
        package["transport"]["type"].as_str(),
        Some("streamable-http")
    );
    let url = package["transport"]["url"].as_str().expect("transport url");
    assert!(
        url.ends_with("/api/v1/mcp/message"),
        "the transport must point at the MCP endpoint, got {url}"
    );

    let workflow = repo_file(".github/workflows/image.yml");
    assert!(
        workflow.contains(&format!("io.modelcontextprotocol.server.name={name}")),
        "image.yml must label the image with the server.json name {name}"
    );
}
