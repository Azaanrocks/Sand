use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;
use winorchestrator_core::fsutil;
use winorchestrator_core::process::{self, RunOptions};
use winorchestrator_core::{
    Dependency, DependencyEcosystem, Entrypoint, EntrypointKind, Error, ResolutionPlan, Result,
    RuntimeKind, RuntimeRecord, Version, VersionReq,
};

use crate::env::SandboxEnvironment;
use crate::layout::SandboxLayout;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupMode {
    Auto,
    Skip,
}

#[derive(Clone, Debug)]
pub struct SetupStep {
    pub name: String,
    pub command: String,
    pub success: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Default)]
pub struct SetupReport {
    pub steps: Vec<SetupStep>,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
}

impl SetupReport {
    fn ok(&mut self, name: &str, command: &str, detail: impl Into<String>) {
        self.steps.push(SetupStep {
            name: name.to_string(),
            command: command.to_string(),
            success: true,
            detail: detail.into(),
        });
    }

    fn warn(&mut self, message: impl Into<String>) {
        self.warnings.push(message.into());
    }

    fn note(&mut self, message: impl Into<String>) {
        self.notes.push(message.into());
    }
}

fn run_command(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &SandboxEnvironment,
    timeout: Duration,
) -> Result<process::CommandOutcome> {
    let program_text = program.display().to_string();
    let args_ref: Vec<&str> = args.iter().map(|arg| arg.as_str()).collect();
    let mut options = RunOptions::default().timeout(timeout).cwd(cwd);
    options.env = env.pairs();
    let outcome = process::run_capture(&program_text, &args_ref, &options);
    if outcome.spawn_error.is_some() {
        return Err(Error::Message(format!(
            "could not start {}: {}",
            program.display(),
            outcome.spawn_error.unwrap_or_default()
        )));
    }
    Ok(outcome)
}

fn command_text(program: &Path, args: &[String]) -> String {
    let args: Vec<String> = args.to_vec();
    process::format_command(&program.display().to_string(), &args)
}

fn tail(text: &str, lines: usize) -> String {
    let collected: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    collected
        .iter()
        .skip(collected.len().saturating_sub(lines))
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Collect deterministic dependency coordinates for exactly one ecosystem.
///
/// This is the shared part of the Python treatment: only runtime/build
/// dependencies are installed, duplicates are removed, and a package from
/// another ecosystem can never reach the wrong package manager.
fn ecosystem_dependencies<'a>(
    plan: &'a ResolutionPlan,
    ecosystem: DependencyEcosystem,
) -> Vec<&'a Dependency> {
    let mut seen = BTreeSet::new();
    let mut selected: Vec<&'a Dependency> = plan
        .dependencies
        .iter()
        .filter(|dependency| dependency.ecosystem == ecosystem)
        .filter(|dependency| {
            matches!(
                dependency.kind,
                winorchestrator_core::DependencyKind::Runtime
                    | winorchestrator_core::DependencyKind::Build
            )
        })
        .filter(|dependency| !dependency.name.trim().is_empty())
        .filter(|dependency| {
            let key = format!(
                "{}|{}",
                dependency.name.trim().to_ascii_lowercase(),
                dependency
                    .requirement
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            );
            seen.insert(key)
        })
        .collect();
    selected.sort_by(|a, b| {
        a.name
            .trim()
            .to_ascii_lowercase()
            .cmp(&b.name.trim().to_ascii_lowercase())
            .then_with(|| a.requirement.cmp(&b.requirement))
    });
    selected
}

pub fn run_setup(
    layout: &SandboxLayout,
    plan: &ResolutionPlan,
    runtimes: &[RuntimeRecord],
    entrypoint: &Entrypoint,
    mode: SetupMode,
    offline: bool,
) -> Result<SetupReport> {
    let mut report = SetupReport::default();
    if mode == SetupMode::Skip {
        report.note("Dependency setup was skipped (--no-setup); the project runs against the sandboxed runtimes only.");
        return Ok(report);
    }
    let env = SandboxEnvironment::build(layout, runtimes, &Default::default());
    let needs_python = plan
        .languages
        .iter()
        .any(|language| language.runtime() == Some(RuntimeKind::Python))
        || plan
            .requirements
            .iter()
            .any(|requirement| requirement.runtime == RuntimeKind::Python);
    if needs_python {
        setup_python(layout, plan, runtimes, &env, offline, &mut report)?;
    }

    // Refresh the environment so later tools can see the new venv Scripts dir.
    let env = SandboxEnvironment::build(layout, runtimes, &Default::default());

    let needs_node = plan
        .languages
        .iter()
        .any(|language| matches!(language.runtime(), Some(RuntimeKind::Node)))
        || plan
            .dependencies
            .iter()
            .any(|dependency| dependency.ecosystem == DependencyEcosystem::Node);
    if needs_node {
        setup_node(layout, plan, runtimes, &env, offline, &mut report)?;
    }

    let needs_java = plan
        .languages
        .iter()
        .any(|language| language.runtime() == Some(RuntimeKind::Java))
        || plan
            .requirements
            .iter()
            .any(|requirement| requirement.runtime == RuntimeKind::Java)
        || plan
            .dependencies
            .iter()
            .any(|dependency| dependency.ecosystem == DependencyEcosystem::Java);
    if needs_java {
        setup_java_dependencies(layout, plan, runtimes, &env, offline, &mut report)?;
    }
    if entrypoint.kind == EntrypointKind::JavaMain {
        setup_java(layout, runtimes, &env, &mut report)?;
    }

    let needs_rust = plan
        .languages
        .iter()
        .any(|language| language.runtime() == Some(RuntimeKind::Rust))
        || plan
            .requirements
            .iter()
            .any(|requirement| requirement.runtime == RuntimeKind::Rust)
        || plan
            .dependencies
            .iter()
            .any(|dependency| dependency.ecosystem == DependencyEcosystem::Rust);
    if needs_rust {
        setup_rust(layout, plan, runtimes, &env, offline, &mut report)?;
    }

    let needs_go = plan
        .languages
        .iter()
        .any(|language| language.runtime() == Some(RuntimeKind::Go))
        || plan
            .requirements
            .iter()
            .any(|requirement| requirement.runtime == RuntimeKind::Go)
        || plan
            .dependencies
            .iter()
            .any(|dependency| dependency.ecosystem == DependencyEcosystem::Go);
    if needs_go {
        setup_go(layout, plan, runtimes, &env, offline, &mut report)?;
    }

    Ok(report)
}

fn runtime(runtimes: &[RuntimeRecord], kind: RuntimeKind) -> Result<&RuntimeRecord> {
    runtimes
        .iter()
        .find(|runtime| runtime.runtime == kind)
        .ok_or_else(|| Error::MissingRuntime(kind.display_name().to_string()))
}

fn setup_python(
    layout: &SandboxLayout,
    plan: &ResolutionPlan,
    runtimes: &[RuntimeRecord],
    base_env: &SandboxEnvironment,
    offline: bool,
    report: &mut SetupReport,
) -> Result<()> {
    let runtime = runtime(runtimes, RuntimeKind::Python)?;
    let venv_python = layout.venv.join("Scripts").join("python.exe");
    if !venv_python.is_file() {
        let args = vec![
            "-m".to_string(),
            "venv".to_string(),
            layout.venv.display().to_string(),
        ];
        let outcome = run_command(
            &runtime.executable,
            &args,
            &layout.workspace,
            base_env,
            Duration::from_secs(600),
        )?;
        let text = command_text(&runtime.executable, &args);
        if !outcome.success {
            return Err(Error::Message(format!(
                "could not create the isolated Python environment with `{text}`:\n{}",
                tail(&outcome.combined(), 20)
            )));
        }
        report.ok(
            "python-venv",
            &text,
            format!("created {}", layout.venv.display()),
        );
    }

    let env = SandboxEnvironment::build(layout, runtimes, &Default::default());

    // Build the full dependency spec list from the plan (manifest + AST),
    // applying ecosystem filtering, lxml relaxation, and Flask cap injection.
    let specs = python_dependency_specs(plan, Some(runtime.version));
    if specs.is_empty() {
        report.note("No Python dependencies were declared or discovered; the venv contains only the runtime's bundled tooling.");
        return Ok(());
    }

    // Group legacy Flask together with its transitive caps so pip resolves
    // them in one pass and can never pull in Werkzeug 2+/3+.
    let batches = pip_install_batches(&specs);
    let mut installed = 0usize;
    let mut skipped: Vec<String> = Vec::new();

    for batch in &batches {
        let mut install_args = vec![
            "-m".to_string(),
            "pip".to_string(),
            "install".to_string(),
            "--disable-pip-version-check".to_string(),
            "--no-input".to_string(),
        ];
        if offline {
            install_args.push("--no-index".to_string());
        }
        install_args.extend(batch.iter().cloned());

        let outcome = run_command(
            &venv_python,
            &install_args,
            &layout.workspace,
            &env,
            Duration::from_secs(10 * 60),
        )?;
        if outcome.success {
            installed += batch.len();
        } else {
            let label = batch.join(" ");
            let detail = tail(&outcome.combined(), 5);
            report.warn(format!(
                "Could not install Python package(s) `{label}` (may be incompatible with this Python version or unavailable). Skipping. Detail: {detail}"
            ));
            skipped.extend(batch.iter().cloned());
        }
    }

    if offline {
        report.warn(
            "Offline mode is on: Python package installation is limited to locally cached wheels.",
        );
    }

    if installed > 0 {
        report.ok(
            "python-pip",
            &format!("pip install ({installed} package(s))"),
            format!(
                "installed {installed} Python package(s) into the sandbox venv{}",
                if skipped.is_empty() {
                    String::new()
                } else {
                    format!("; {} skipped (see warnings)", skipped.len())
                }
            ),
        );
    }
    Ok(())
}

/// Collect pip install specs from the plan, applying:
/// - ecosystem filtering (never pass Node/Java/Rust/Go deps to pip)
/// - npm-style constraint rejection (^1.0, ~1.0 are not valid pip specs)
/// - lxml relaxation on Windows Python 3.9
fn python_dependency_specs(plan: &ResolutionPlan, python_version: Option<Version>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut specs = Vec::new();
    for dependency in ecosystem_dependencies(plan, DependencyEcosystem::Python) {
        let name = dependency.name.trim();
        if name.is_empty() || name.contains('/') || name.contains('\\') || name == "python" {
            continue;
        }
        // Reject npm/Cargo-style semver constraints — not valid pip specifiers.
        if let Some(req) = dependency.requirement.as_deref() {
            let r = req.trim();
            if r.starts_with('^') || (r.starts_with('~') && !r.starts_with("~=")) {
                continue;
            }
        }
        let mut spec = name.to_string();
        if let Some(requirement) = dependency.requirement.as_deref() {
            let requirement = requirement.trim();
            if !requirement.is_empty()
                && requirement != "*"
                && requirement
                    .chars()
                    .next()
                    .map(|ch| matches!(ch, '<' | '>' | '=' | '!' | '~' | '^'))
                    .unwrap_or(false)
                && !requirement.starts_with('^')
                && !(requirement.starts_with('~') && !requirement.starts_with("~="))
            {
                spec.push_str(requirement);
            }
        }
        if seen.insert(spec.to_ascii_lowercase()) {
            specs.push(spec);
        }
    }
    relax_legacy_lxml(&mut specs, python_version);
    specs.sort();
    specs
}

/// The distribution name part of a pip requirement specifier.
fn spec_name(spec: &str) -> &str {
    spec.split(|ch: char| matches!(ch, '<' | '>' | '=' | '!' | '~' | ' '))
        .next()
        .unwrap_or(spec)
        .trim()
}

fn spec_key(spec: &str) -> String {
    spec_name(spec)
        .to_ascii_lowercase()
        .replace('_', "-")
        .replace('.', "-")
}

fn spec_requirement(spec: &str) -> Option<&str> {
    let index = spec.find(|ch: char| matches!(ch, '<' | '>' | '=' | '!' | '~' | ' '))?;
    let requirement = spec[index..].trim();
    (!requirement.is_empty()).then_some(requirement)
}

/// Returns true when `spec` is a Flask pin that requires a pre-2.0 runtime
/// (e.g. `Flask==1.1.2`, `flask<2`, `Flask>=0.12,<2`).
fn is_legacy_flask(spec: &str) -> bool {
    if !spec_name(spec).eq_ignore_ascii_case("flask") {
        return false;
    }
    let Some(requirement) = spec_requirement(spec).and_then(VersionReq::parse) else {
        // No version constraint — could be any Flask; don't apply the caps.
        return false;
    };
    // Legacy if the minimum is below 2.0 OR the range explicitly excludes 2.0+.
    (requirement
        .minimum()
        .map(|min| min < Version::new(2, 0, 0))
        == Some(true)
        || requirement
            .upper_exclusive()
            .map(|upper| upper <= Version::new(2, 0, 0))
            == Some(true))
        && !requirement.satisfies(Version::new(2, 0, 0))
}

const FLASK_LEGACY_CAPS: [&str; 4] = [
    "Werkzeug<2.0",
    "Jinja2<3.1",
    "itsdangerous<2.1",
    "markupsafe<2.1",
];

const LXML_RELAXED_SPEC: &str = "lxml>=4.6.3,<5.0";

/// On Windows Python 3.9, lxml pins below 4.6.3 have no prebuilt wheel and
/// require a C compiler. Relax them so pip can pick the cp39 binary wheel.
fn relax_legacy_lxml(specs: &mut [String], python_version: Option<Version>) {
    if !cfg!(windows) {
        return;
    }
    let Some(version) = python_version else {
        return;
    };
    if version.major != 3 || version.minor != 9 {
        return;
    }
    let target = Version::new(4, 6, 3);
    for spec in specs.iter_mut() {
        if !spec_name(spec).eq_ignore_ascii_case("lxml") {
            continue;
        }
        let Some(raw) = spec_requirement(spec) else {
            continue;
        };
        let Some(requirement) = VersionReq::parse(raw) else {
            continue;
        };
        if requirement.satisfies(target) {
            continue;
        }
        // ==4.5.x exact pins or anything capped below 4.6.3.
        let old_equal_pin = raw.starts_with("==4.5") || raw.starts_with("=4.5");
        let capped_below_wheel = requirement
            .upper_exclusive()
            .map(|upper| upper <= target)
            .unwrap_or(false);
        if old_equal_pin || capped_below_wheel {
            *spec = LXML_RELAXED_SPEC.to_string();
        }
    }
}

/// Group a legacy Flask spec with its four transitive caps into one batch so
/// pip resolves them together and cannot pull in Werkzeug 2+. All other
/// packages get their own single-item batch so one failure does not block the rest.
fn pip_install_batches(specs: &[String]) -> Vec<Vec<String>> {
    let Some((flask_index, _)) = specs
        .iter()
        .enumerate()
        .find(|(_, spec)| is_legacy_flask(spec))
    else {
        return specs.iter().map(|s| vec![s.clone()]).collect();
    };
    let cap_keys: BTreeSet<String> = FLASK_LEGACY_CAPS.iter().map(|c| spec_key(c)).collect();
    let mut flask_batch = Vec::with_capacity(FLASK_LEGACY_CAPS.len() + 1);
    flask_batch.push(specs[flask_index].clone());
    for cap in FLASK_LEGACY_CAPS {
        flask_batch.push(cap.to_string());
    }
    let mut batches = vec![flask_batch];
    for (index, spec) in specs.iter().enumerate() {
        if index == flask_index || cap_keys.contains(&spec_key(spec)) {
            continue;
        }
        batches.push(vec![spec.clone()]);
    }
    batches
}

/// npm package names, including scoped names such as `@babel/core`.
fn valid_npm_name(name: &str) -> bool {
    let name = name.trim();
    if name.is_empty()
        || name.eq_ignore_ascii_case("node")
        || name.contains('\\')
        || name.contains(char::is_whitespace)
    {
        return false;
    }
    let (scope, package) = if let Some(rest) = name.strip_prefix('@') {
        match rest.split_once('/') {
            Some((scope, package)) if !scope.is_empty() && !package.is_empty() => {
                (Some(scope), package)
            }
            _ => return false,
        }
    } else {
        (None, name)
    };
    let valid_part = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    scope.map(valid_part).unwrap_or(true) && valid_part(package)
}

/// Build npm `name@version` specifiers from the plan, never from another
/// ecosystem. Whitespace-separated npm ranges are rejected because they cannot
/// be passed as a single argv element.
fn node_dependency_specs(plan: &ResolutionPlan) -> Vec<String> {
    let mut specs = Vec::new();
    for dependency in ecosystem_dependencies(plan, DependencyEcosystem::Node) {
        let name = dependency.name.trim();
        if !valid_npm_name(name) {
            continue;
        }
        let mut spec = name.to_string();
        if let Some(requirement) = dependency.requirement.as_deref() {
            let requirement = requirement.trim();
            if !requirement.is_empty()
                && requirement != "*"
                && !requirement.chars().any(char::is_whitespace)
                && !requirement.contains("||")
            {
                spec.push('@');
                spec.push_str(requirement);
            }
        }
        specs.push(spec);
    }
    specs.sort();
    specs
}

/// Legacy native addons that have no prebuilt binaries on Node 18+.
/// Mirrors the runtime bound emitted by the analyzer.
const LEGACY_NODE_ADDONS: &[(&str, (u32, u32, u32), &str)] = &[
    ("node-sass", (9, 0, 0), "node-sass<9"),
    ("grpc", (1, 25, 0), "grpc<1.25"),
    ("fibers", (5, 0, 0), "fibers<5"),
    ("bcrypt", (5, 0, 0), "bcrypt<5"),
    ("serialport", (9, 0, 0), "serialport<9"),
    ("sqlite3", (5, 0, 0), "sqlite3<5"),
    ("react-scripts", (5, 0, 0), "react-scripts<5"),
    ("node-gyp", (8, 0, 0), "node-gyp<8"),
];

fn legacy_node_addon(spec: &str) -> Option<&'static str> {
    let (name, requirement) = if let Some(rest) = spec.strip_prefix('@') {
        match rest.rsplit_once('@') {
            Some((package, version)) => (format!("@{package}"), version),
            None => (format!("@{rest}"), ""),
        }
    } else {
        match spec.rsplit_once('@') {
            Some((package, version)) => (package.to_string(), version),
            None => (spec.to_string(), ""),
        }
    };
    let name = name.trim().trim_start_matches('@').to_ascii_lowercase();
    let clean = requirement
        .trim()
        .trim_start_matches(|c| matches!(c, '^' | '~' | '=' | '<' | '>' | '!'));
    let version = Version::parse(clean)?;
    for &(package, (major, minor, patch), label) in LEGACY_NODE_ADDONS {
        if name == package && version < Version::new(major, minor, patch) {
            return Some(label);
        }
    }
    None
}

fn setup_node(
    layout: &SandboxLayout,
    plan: &ResolutionPlan,
    runtimes: &[RuntimeRecord],
    env: &SandboxEnvironment,
    offline: bool,
    report: &mut SetupReport,
) -> Result<()> {
    let package_json = layout.workspace.join("package.json");
    if !package_json.is_file() {
        return Ok(());
    }
    let node_modules = layout.workspace.join("node_modules");
    if node_modules.is_dir() {
        report.note("node_modules already exists in the staged workspace; skipping npm install.");
        return Ok(());
    }
    let runtime = runtime(runtimes, RuntimeKind::Node)?;
    let npm = runtime
        .companion("npm.cmd")
        .cloned()
        .or_else(|| {
            let candidate = runtime.home.join("npm.cmd");
            candidate.is_file().then_some(candidate)
        })
        .ok_or_else(|| {
            Error::MissingRuntime("npm.cmd (the sandbox Node.js runtime has no npm)".to_string())
        })?;

    // One spec per batch: a single unresolvable package cannot block the rest.
    // An empty batch is a plain `npm install` for the manifest itself.
    let specs = node_dependency_specs(plan);
    let mut batches: Vec<Vec<String>> = specs.iter().map(|spec| vec![spec.clone()]).collect();
    if batches.is_empty() {
        batches.push(Vec::new());
    }

    let mut installed = 0usize;
    let mut manifest_installed = false;
    let mut skipped: Vec<String> = Vec::new();
    for batch in &batches {
        if let Some(spec) = batch.first() {
            if let Some(label) = legacy_node_addon(spec) {
                if runtime.version.major > 16 {
                    report.warn(format!(
                        "Skipping `{label}`: no prebuilt binary exists for Node {}; \
                         the analyzer requires Node <=16 for this project.",
                        runtime.version
                    ));
                    skipped.push(spec.clone());
                    continue;
                }
            }
        }

        let mut args = vec![
            "install".to_string(),
            "--no-save".to_string(),
            "--no-audit".to_string(),
            "--no-fund".to_string(),
        ];
        if offline {
            args.push("--offline".to_string());
        }
        args.extend(batch.iter().cloned());

        let outcome = run_command(
            &npm,
            &args,
            &layout.workspace,
            env,
            Duration::from_secs(30 * 60),
        )?;
        if outcome.success {
            if batch.is_empty() {
                manifest_installed = true;
            } else {
                installed += batch.len();
            }
        } else {
            let label = if batch.is_empty() {
                "package.json".to_string()
            } else {
                batch.join(" ")
            };
            report.warn(format!(
                "Could not install Node package(s) `{label}` (unavailable or incompatible with Node {}). Skipping. Detail: {}",
                runtime.version,
                tail(&outcome.combined(), 5)
            ));
            skipped.extend(batch.iter().cloned());
        }
    }

    if offline {
        report.warn(
            "Offline mode is on: npm install is limited to the sandbox npm cache.",
        );
    }
    if installed > 0 || manifest_installed {
        let detail = if installed == 0 {
            "installed package.json dependencies into the sandbox workspace".to_string()
        } else {
            format!(
                "installed {installed} Node package(s) into the sandbox workspace{}",
                if skipped.is_empty() {
                    String::new()
                } else {
                    format!("; {} skipped (see warnings)", skipped.len())
                }
            )
        };
        report.ok("node-npm", "npm install (plan-driven)", detail);
    }
    Ok(())
}

/// Java dependencies can only be resolved by the project's own build tool.
fn java_build_tool(layout: &SandboxLayout, plan: &ResolutionPlan) -> Option<&'static str> {
    if plan
        .entrypoints
        .iter()
        .any(|entrypoint| entrypoint.kind == EntrypointKind::Maven)
        || layout.workspace.join("pom.xml").is_file()
    {
        return Some("maven");
    }
    if plan
        .entrypoints
        .iter()
        .any(|entrypoint| entrypoint.kind == EntrypointKind::Gradle)
        || layout.workspace.join("build.gradle").is_file()
        || layout.workspace.join("build.gradle.kts").is_file()
    {
        return Some("gradle");
    }
    None
}

fn java_dependency_specs(plan: &ResolutionPlan) -> Vec<String> {
    ecosystem_dependencies(plan, DependencyEcosystem::Java)
        .into_iter()
        .map(|dependency| match dependency.requirement.as_deref() {
            Some(version) if !version.trim().is_empty() => {
                format!("{}@{}", dependency.name.trim(), version.trim())
            }
            _ => dependency.name.trim().to_string(),
        })
        .collect()
}

fn build_tool_program(layout: &SandboxLayout, names: &[&str], fallback: &str) -> Option<PathBuf> {
    for name in names {
        let candidate = layout.workspace.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    process::which(fallback)
}

fn setup_java_dependencies(
    layout: &SandboxLayout,
    plan: &ResolutionPlan,
    runtimes: &[RuntimeRecord],
    env: &SandboxEnvironment,
    offline: bool,
    report: &mut SetupReport,
) -> Result<()> {
    let specs = java_dependency_specs(plan);
    if specs.is_empty() {
        report.note("No Java dependencies were declared or discovered.");
        return Ok(());
    }
    let _java = runtime(runtimes, RuntimeKind::Java)?;

    let (program, args) = match java_build_tool(layout, plan) {
        Some("maven") => {
            let Some(program) = build_tool_program(layout, &["mvnw.cmd", "mvnw"], "mvn.cmd")
            else {
                report.warn("Maven dependencies were declared but no mvn/mvnw executable was found; skipping resolution.");
                return Ok(());
            };
            let mut args = vec![
                "-B".to_string(),
                "-q".to_string(),
                "-DskipTests".to_string(),
                format!(
                    "-DoutputDirectory={}",
                    layout.workspace.join("lib").display()
                ),
                "dependency:copy-dependencies".to_string(),
            ];
            if offline {
                args.push("-o".to_string());
            }
            (program, args)
        }
        Some("gradle") => {
            let Some(program) =
                build_tool_program(layout, &["gradlew.bat", "gradlew"], "gradle.bat")
            else {
                report.warn("Gradle dependencies were declared but no gradle executable was found; skipping resolution.");
                return Ok(());
            };
            let mut args = vec![
                "--no-daemon".to_string(),
                "-q".to_string(),
                "dependencies".to_string(),
            ];
            if offline {
                args.push("--offline".to_string());
            }
            (program, args)
        }
        _ => {
            report.warn(format!(
                "{} Java dependency coordinate(s) were declared but no pom.xml or build.gradle was found; \
                 add a build manifest so they can be resolved deterministically. Declared: {}",
                specs.len(),
                specs.join(", ")
            ));
            return Ok(());
        }
    };

    let outcome = run_command(
        &program,
        &args,
        &layout.workspace,
        env,
        Duration::from_secs(30 * 60),
    )?;
    let display = command_text(&program, &args);
    if outcome.success {
        report.ok(
            "java-deps",
            &display,
            format!("resolved {} declared Java dependency coordinate(s)", specs.len()),
        );
    } else {
        report.warn(format!(
            "Could not pre-resolve Java dependencies with `{display}`. The build tool will retry during launch. Detail: {}",
            tail(&outcome.combined(), 5)
        ));
    }
    if offline {
        report.warn("Offline mode is on: Java dependency resolution is limited to the local Maven/Gradle cache.");
    }
    Ok(())
}

fn setup_rust(
    layout: &SandboxLayout,
    plan: &ResolutionPlan,
    runtimes: &[RuntimeRecord],
    env: &SandboxEnvironment,
    offline: bool,
    report: &mut SetupReport,
) -> Result<()> {
    if !layout.workspace.join("Cargo.toml").is_file() {
        return Ok(());
    }
    let runtime = runtime(runtimes, RuntimeKind::Rust)?;
    let cargo = runtime
        .companion("cargo.exe")
        .cloned()
        .unwrap_or_else(|| runtime.executable.clone());
    let crates = ecosystem_dependencies(plan, DependencyEcosystem::Rust);
    if crates.is_empty() {
        report.note("No Rust crates were declared in a parsed manifest; cargo will use Cargo.toml directly.");
    } else {
        report.note(format!(
            "{} Rust crate(s) declared in the plan; cargo will resolve them from Cargo.toml.",
            crates.len()
        ));
    }

    // Locked fetch first so a stale lockfile cannot silently change versions;
    // fall back to an unlocked fetch with a warning instead of failing the run.
    let mut attempts: Vec<Vec<String>> = Vec::new();
    if offline {
        attempts.push(vec!["fetch".to_string(), "--offline".to_string()]);
    } else if layout.workspace.join("Cargo.lock").is_file() {
        attempts.push(vec!["fetch".to_string(), "--locked".to_string()]);
        attempts.push(vec!["fetch".to_string()]);
    } else {
        attempts.push(vec!["fetch".to_string()]);
    }

    for (index, args) in attempts.iter().enumerate() {
        let outcome = run_command(
            &cargo,
            args,
            &layout.workspace,
            env,
            Duration::from_secs(30 * 60),
        )?;
        if outcome.success {
            report.ok(
                "rust-fetch",
                &command_text(&cargo, args),
                format!(
                    "pre-fetched Rust dependencies into the sandbox cargo cache{}",
                    if index > 0 {
                        " (after refreshing Cargo.lock)"
                    } else {
                        ""
                    }
                ),
            );
            return Ok(());
        }
        let detail = tail(&outcome.combined(), 5);
        if index + 1 < attempts.len() {
            report.warn(format!(
                "`{}` failed; retrying without --locked. Detail: {detail}",
                command_text(&cargo, args)
            ));
        } else {
            report.warn(format!(
                "Could not pre-fetch Rust dependencies with `{}`; cargo will retry during launch. Detail: {detail}",
                command_text(&cargo, args)
            ));
        }
    }
    Ok(())
}

fn setup_go(
    layout: &SandboxLayout,
    plan: &ResolutionPlan,
    runtimes: &[RuntimeRecord],
    env: &SandboxEnvironment,
    offline: bool,
    report: &mut SetupReport,
) -> Result<()> {
    if !layout.workspace.join("go.mod").is_file() {
        return Ok(());
    }
    let runtime = runtime(runtimes, RuntimeKind::Go)?;
    let modules = ecosystem_dependencies(plan, DependencyEcosystem::Go);
    if modules.is_empty() {
        report.note("No Go modules were declared in go.mod; go will resolve them directly.");
    } else {
        report.note(format!(
            "{} Go module(s) declared in the plan; go mod download will resolve them.",
            modules.len()
        ));
    }

    // A cloned environment keeps the sandbox PATH intact while forbidding
    // network fetches in offline mode.
    let mut env = env.clone();
    if offline {
        env.set("GOPROXY", "off");
    }
    let args = vec!["mod".to_string(), "download".to_string()];
    let outcome = run_command(
        &runtime.executable,
        &args,
        &layout.workspace,
        &env,
        Duration::from_secs(30 * 60),
    )?;
    if outcome.success {
        report.ok(
            "go-mod",
            &command_text(&runtime.executable, &args),
            "pre-fetched Go modules into the sandbox module cache",
        );
    } else {
        report.warn(format!(
            "Could not pre-fetch Go modules with `{}`; go will retry during launch. Detail: {}",
            command_text(&runtime.executable, &args),
            tail(&outcome.combined(), 5)
        ));
    }
    if offline {
        report.warn("Offline mode is on: Go module resolution is limited to the local module cache.");
    }
    Ok(())
}

fn setup_java(
    layout: &SandboxLayout,
    runtimes: &[RuntimeRecord],
    env: &SandboxEnvironment,
    report: &mut SetupReport,
) -> Result<()> {
    let runtime = runtime(runtimes, RuntimeKind::Java)?;
    let javac = runtime
        .companion("javac.exe")
        .cloned()
        .or_else(|| {
            let candidate = runtime.home.join("bin").join("javac.exe");
            candidate.is_file().then_some(candidate)
        })
        .ok_or_else(|| {
            Error::MissingRuntime(
                "javac.exe (a JDK, not a JRE, is required to compile Java sources)".to_string(),
            )
        })?;
    let sources = find_sources(&layout.workspace, "java")?;
    if sources.is_empty() {
        return Err(Error::NoEntrypoint(
            "the Java entrypoint was detected but no .java sources were found".to_string(),
        ));
    }
    fsutil::ensure_dir(&layout.classes)?;
    let argfile = layout.meta.join("javac.args");
    let mut argfile_text = String::from("-encoding UTF-8\n");
    for source in &sources {
        let text = source.display().to_string().replace('\\', "/");
        argfile_text.push('"');
        argfile_text.push_str(&text.replace('"', "\\\""));
        argfile_text.push_str("\"\n");
    }
    fsutil::write_utf8(&argfile, &argfile_text)?;

    let mut args = vec![
        "-encoding".to_string(),
        "UTF-8".to_string(),
        "-d".to_string(),
        layout.classes.display().to_string(),
    ];
    // Maven dependency:copy-dependencies places declared jars here.
    let lib = layout.workspace.join("lib");
    if lib.is_dir() {
        args.push("-cp".to_string());
        args.push(lib.join("*").display().to_string());
    }
    args.push(format!("@{}", argfile.display()));
    let outcome = run_command(
        &javac,
        &args,
        &layout.workspace,
        env,
        Duration::from_secs(15 * 60),
    )?;
    let text = command_text(&javac, &args);
    if !outcome.success {
        return Err(Error::Message(format!(
            "javac failed with `{text}`:\n{}",
            tail(&outcome.combined(), 30)
        )));
    }
    report.ok(
        "java-compile",
        &text,
        format!("compiled {} Java source file(s)", sources.len()),
    );
    Ok(())
}

fn find_sources(root: &Path, extension: &str) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|source| Error::Io {
            context: format!(" while reading {}", dir.display()),
            source,
        })? {
            let entry = entry.map_err(|source| Error::Io {
                context: format!(" while reading {}", dir.display()),
                source,
            })?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if matches!(
                    name.as_str(),
                    "target" | "build" | "out" | "classes" | ".git" | ".gradle"
                ) {
                    continue;
                }
                stack.push(path);
            } else if path
                .extension()
                .and_then(|value| value.to_str())
                .map(|value| value.eq_ignore_ascii_case(extension))
                .unwrap_or(false)
            {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use winorchestrator_core::DependencyOrigin;

    fn python_dep(name: &str, requirement: Option<&str>) -> winorchestrator_core::Dependency {
        winorchestrator_core::Dependency {
            name: name.to_string(),
            requirement: requirement.map(str::to_string),
            kind: winorchestrator_core::DependencyKind::Runtime,
            ecosystem: winorchestrator_core::DependencyEcosystem::Python,
            source_file: "requirements.txt".to_string(),
            origin: DependencyOrigin::Manifest,
        }
    }

    #[test]
    fn dependency_specs_are_deterministic() {
        let mut plan = ResolutionPlan::new(PathBuf::from("C:\\repo"), "repo".to_string());
        plan.dependencies.push(python_dep("requests", Some(">=2.31")));
        plan.dependencies.push(python_dep("requests", Some(">=2.31")));
        assert_eq!(
            python_dependency_specs(&plan, None),
            vec!["requests>=2.31"]
        );
    }

    #[test]
    fn npm_deps_are_never_passed_to_pip() {
        let mut plan = ResolutionPlan::new(PathBuf::from("C:\\repo"), "repo".to_string());
        plan.dependencies.push(winorchestrator_core::Dependency {
            name: "axios".to_string(),
            requirement: Some("^1.7.0".to_string()),
            kind: winorchestrator_core::DependencyKind::Runtime,
            ecosystem: winorchestrator_core::DependencyEcosystem::Node,
            source_file: "package.json".to_string(),
            origin: DependencyOrigin::Manifest,
        });
        plan.dependencies.push(python_dep("flask", Some(">=3.0")));
        let specs = python_dependency_specs(&plan, None);
        assert!(!specs.iter().any(|s| s.contains("axios")), "axios must not reach pip");
        assert!(specs.iter().any(|s| s.starts_with("flask")));
    }

    #[test]
    fn legacy_flask_and_caps_share_one_pip_batch() {
        let mut plan = ResolutionPlan::new(PathBuf::from("C:\\repo"), "repo".to_string());
        plan.dependencies.push(python_dep("Flask", Some("==1.1.2")));
        plan.dependencies.push(python_dep("requests", Some(">=2.23")));
        let specs = python_dependency_specs(&plan, Some(Version::new(3, 9, 24)));
        let batches = pip_install_batches(&specs);
        let flask_batch = batches
            .iter()
            .find(|b| b.iter().any(|s| s.to_ascii_lowercase().starts_with("flask")))
            .expect("flask batch");
        assert_eq!(flask_batch.len(), 5, "Flask + 4 caps must be one command");
        for cap in FLASK_LEGACY_CAPS {
            assert!(flask_batch.iter().any(|s| s.eq_ignore_ascii_case(cap)), "missing cap {cap}");
        }
        // requests must be a separate batch
        let req_batch = batches
            .iter()
            .find(|b| b.iter().any(|s| s.starts_with("requests")))
            .expect("requests batch");
        assert_eq!(req_batch, &vec!["requests>=2.23".to_string()]);
    }

    #[test]
    fn modern_flask_is_not_capped() {
        let mut plan = ResolutionPlan::new(PathBuf::from("C:\\repo"), "repo".to_string());
        plan.dependencies.push(python_dep("Flask", Some(">=3.0")));
        let specs = python_dependency_specs(&plan, Some(Version::new(3, 12, 0)));
        let batches = pip_install_batches(&specs);
        assert_eq!(batches, vec![vec!["Flask>=3.0".to_string()]]);
    }

    #[test]
    fn lxml_relaxed_for_python_39_on_windows() {
        if !cfg!(windows) { return; }
        let mut plan = ResolutionPlan::new(PathBuf::from("C:\\repo"), "repo".to_string());
        plan.dependencies.push(python_dep("lxml", Some("==4.5.1")));
        let specs = python_dependency_specs(&plan, Some(Version::new(3, 9, 24)));
        assert_eq!(specs, vec![LXML_RELAXED_SPEC.to_string()]);

        // Should NOT relax on Python 3.10
        let mut plan2 = ResolutionPlan::new(PathBuf::from("C:\\repo"), "repo".to_string());
        plan2.dependencies.push(python_dep("lxml", Some("==4.5.1")));
        let specs2 = python_dependency_specs(&plan2, Some(Version::new(3, 10, 0)));
        assert_eq!(specs2, vec!["lxml==4.5.1".to_string()]);
    }

    fn dep(
        name: &str,
        requirement: Option<&str>,
        ecosystem: DependencyEcosystem,
    ) -> winorchestrator_core::Dependency {
        winorchestrator_core::Dependency {
            name: name.to_string(),
            requirement: requirement.map(str::to_string),
            kind: winorchestrator_core::DependencyKind::Runtime,
            ecosystem,
            source_file: "manifest".to_string(),
            origin: DependencyOrigin::Manifest,
        }
    }

    #[test]
    fn node_specs_are_ecosystem_filtered_and_deterministic() {
        let mut plan = ResolutionPlan::new(PathBuf::from("C:\\repo"), "repo".to_string());
        plan.dependencies.push(dep(
            "axios",
            Some("^1.7.0"),
            DependencyEcosystem::Node,
        ));
        plan.dependencies.push(dep(
            "axios",
            Some("^1.7.0"),
            DependencyEcosystem::Node,
        ));
        plan.dependencies.push(dep(
            "requests",
            Some(">=2.31"),
            DependencyEcosystem::Python,
        ));
        plan.dependencies.push(dep(
            "@babel/core",
            Some("~7.24.0"),
            DependencyEcosystem::Node,
        ));
        plan.dependencies
            .push(dep("bad name", Some("1.0"), DependencyEcosystem::Node));
        assert_eq!(
            node_dependency_specs(&plan),
            vec![
                "@babel/core@~7.24.0".to_string(),
                "axios@^1.7.0".to_string()
            ]
        );
    }

    #[test]
    fn legacy_node_addon_detection_is_version_aware() {
        assert!(legacy_node_addon("node-sass@^4.14.1").is_some());
        assert!(legacy_node_addon("node-sass@^9.0.0").is_none());
        assert!(legacy_node_addon("@babel/core@~7.24.0").is_none());
        assert!(legacy_node_addon("axios@1.7.0").is_none());
    }

    #[test]
    fn java_rust_and_go_specs_stay_in_their_ecosystems() {
        let mut plan = ResolutionPlan::new(PathBuf::from("C:\\repo"), "repo".to_string());
        plan.dependencies.push(dep(
            "org.example:lib",
            Some("1.2"),
            DependencyEcosystem::Java,
        ));
        plan.dependencies
            .push(dep("serde", Some("1.0"), DependencyEcosystem::Rust));
        plan.dependencies.push(dep(
            "github.com/example/mod",
            Some("v1.2.3"),
            DependencyEcosystem::Go,
        ));
        assert_eq!(java_dependency_specs(&plan), vec!["org.example:lib@1.2"]);
        assert_eq!(ecosystem_dependencies(&plan, DependencyEcosystem::Rust).len(), 1);
        assert_eq!(ecosystem_dependencies(&plan, DependencyEcosystem::Go).len(), 1);
        assert!(ecosystem_dependencies(&plan, DependencyEcosystem::Python).is_empty());
    }
}
