import path from "node:path";
import {
	requireJob,
	requireNeeds,
	requireText,
	requireValue,
	expression,
	validateGraph,
	validateJobHygiene,
	validateWindowsArchiveSteps,
} from "./common.mjs";

export function validateUnitWorkflow(workflow) {
	const jobs = workflow.jobs;
	validateGraph(jobs, "unittest");
	validateJobHygiene(jobs, "unittest");
	const legacy = {
		"rust-tests": [
			"cargo test --locked -p videnoa-core --lib --tests",
			"cargo test --locked -p videnoa-app --lib --tests",
		],
		"web-build-check": [
			'working-directory":"web',
			"npm ci --no-fund",
			"npm run lint",
			"npm test",
			"npm run build",
		],
		"package-linux64-smoke": [
			"scripts/package_dist.sh",
			"scripts/check_linux_package_compat.sh",
			"scripts/package_dist_archive.sh create",
			"scripts/package_dist_archive.sh verify",
			"scripts/tests/package_dist_archive_test.sh",
			"$HOME/.cargo/registry",
			"videnoa-linux64-smoke.7z",
			"2000m 0",
			"Swatinem/rust-cache@",
			"CARGO_TARGET_DIR",
		],
		"package-win64-smoke": [
			"scripts/package_dist.ps1",
			"videnoa-win64-smoke.7z",
			"-mx=0",
			"7z t $firstVolume",
			"$global:LASTEXITCODE = 0",
			"Swatinem/rust-cache@",
			"CARGO_TARGET_DIR",
		],
		"docker-build-smoke": [
			"docker build -t videnoa-ci-smoke .",
			"videnoa --help",
		],
	};
	for (const [name, contracts] of Object.entries(legacy))
		requireText(requireJob(jobs, name), name, contracts);
	validateWindowsArchiveSteps(jobs["package-win64-smoke"], "package-win64-smoke");
	// In a reusable workflow github.event_name is the caller's event, so only
	// the input itself can switch packaging off (null on push/pull_request).
	const packagingGate = expression("toJSON(inputs.run_packaging_checks) != 'false'");
	for (const name of [
		"controller-package-linux-smoke",
		"controller-package-windows-smoke",
		"controller-docker-smoke",
		"package-linux64-smoke",
		"package-win64-smoke",
		"docker-build-smoke",
	]) {
		requireValue(
			requireJob(jobs, name).if === packagingGate,
			`${name}: must run only when ${packagingGate}`,
		);
	}
	// Windows runs multi-line steps in pwsh, which reports only the last
	// command's exit code; bash -eo pipefail stops at the first failing crate.
	const cargoStep = jobs["rust-tests"].steps.find((step) => step.run?.includes("cargo test --locked -p videnoa-core"));
	requireValue(cargoStep?.shell === "bash", "rust-tests: the Cargo test step must use shell: bash");
	// Controller code is otherwise tested only on Linux.
	const controllerStep = jobs["rust-tests"].steps.find((step) => step.run?.includes("cargo test --locked -p videnoa-controller --lib"));
	requireValue(
		controllerStep?.if === "runner.os == 'Windows'" && controllerStep.shell === "bash",
		"rust-tests: must run cargo test --locked -p videnoa-controller --lib on Windows with shell: bash",
	);
	requireValue(
		jobs["rust-tests"].strategy?.matrix?.os?.includes("windows-latest"),
		"rust-tests: the matrix must include windows-latest",
	);
	for (const name of [
		"package-linux64-smoke",
		"package-win64-smoke",
		"docker-build-smoke",
	]) {
		requireNeeds(jobs[name], name, ["rust-tests", "web-build-check"]);
	}
	for (const name of ["package-linux64-smoke", "package-win64-smoke"]) {
		const cache = jobs[name].steps.find((step) => step.uses?.startsWith("Swatinem/rust-cache@"));
		const mapping = cache?.with?.workspaces?.split(" -> ");
		requireValue(mapping?.length === 2 && mapping[0] === ".", `${name}: invalid cache mapping`);
		const target = mapping[1];
		requireValue(!path.posix.isAbsolute(target) && !path.win32.isAbsolute(target) && !target.includes("${"), `${name}: cache target must be relative`);
		const build = jobs[name].steps.find((step) => step.name === "Build package bundle");
		requireValue(build?.env?.CARGO_TARGET_DIR === `${expression("github.workspace")}/${target}`, `${name}: cache and Cargo target directories differ`);
		requireValue(Boolean(cache.with["prefix-key"]), `${name}: corrected cache requires a new prefix`);
		// The bundled FFmpeg must provide every encoder the UI offers (#6).
		const buildIndex = jobs[name].steps.indexOf(build);
		const verifyIndex = jobs[name].steps.findIndex((step) => step.run?.includes("scripts/media_tools.ps1 -Verify"));
		requireValue(verifyIndex > buildIndex, `${name}: must verify the bundled media tools after building the bundle`);
	}
	requireText(jobs["web-build-check"], "web-build-check", ["actions/upload-artifact@", "worker-web-windows", "if-no-files-found"]);
	requireText(jobs["package-win64-smoke"], "package-win64-smoke", ["actions/download-artifact@", "worker-web-windows", "-FrontendDist"]);
	// The whole workspace is held to fmt, strict Clippy, desktop tests,
	// advisory and license checks.
	const workspaceQuality = requireJob(jobs, "workspace-quality");
	requireText(workspaceQuality, "workspace-quality", [
		"cargo fmt --all -- --check",
		"cargo clippy --locked --workspace --all-targets -- -D warnings",
		"cargo test --locked -p videnoa-desktop",
		"EmbarkStudios/cargo-deny-action@",
		"check advisories licenses",
	]);
	const webBuildStepIndex = workspaceQuality.steps.findIndex((step) =>
		step.run?.includes("npm run build"),
	);
	const desktopTestStep = workspaceQuality.steps.find((step) =>
		step.run?.includes("cargo test --locked -p videnoa-desktop"),
	);
	const desktopTestIndex = workspaceQuality.steps.indexOf(desktopTestStep);
	requireValue(
		webBuildStepIndex >= 0 && desktopTestIndex > webBuildStepIndex,
		"workspace-quality: desktop tests must run after building web assets",
	);
	requireValue(
		desktopTestStep?.env?.VIDENOA_WEB_PREBUILT === "1",
		"workspace-quality: desktop tests must set VIDENOA_WEB_PREBUILT=1",
	);
	requireText(requireJob(jobs, "workflow-contracts"), "workflow-contracts", [
		"npm ci --no-fund",
		"scripts/tests/package_dist_download_test.sh",
		"scripts/tests/package_dist_source_copy_test.sh",
		"scripts/tests/setup_dev_media_tools_test.sh",
		"validate_ci_release_workflows.test.mjs",
	]);
	requireText(requireJob(jobs, "controller-rust"), "controller-rust", [
		'working-directory":"controller-web',
		"npm ci --no-fund",
		"npm run build",
		"cargo fmt --all -- --check",
		"cargo clippy --locked -p videnoa-controller --all-targets --all-features -- -D warnings",
		"cargo test --locked -p videnoa-controller --all-targets",
	]);
	const faultLoad = requireJob(jobs, "controller-fault-load");
	requireNeeds(faultLoad, "controller-fault-load", ["controller-rust"]);
	requireText(faultLoad, "controller-fault-load", [
		"--test auth_contention -- --ignored --nocapture",
		"--test task20",
		"--test task21",
		"--test task21_concurrency",
		"--test task21_filesystem",
		"--test task21_resources",
		"--test task21_security",
	]);
	requireText(requireJob(jobs, "controller-web"), "controller-web", [
		"npm ci --no-fund",
		"npm run lint",
		"npm test -- --run",
		"npm run build",
		"playwright install --with-deps chromium",
		"npm run test:e2e",
	]);
	const linux = requireJob(jobs, "controller-package-linux-smoke");
	requireNeeds(linux, "controller-package-linux-smoke", [
		"controller-rust",
		"controller-web",
	]);
	requireText(linux, "controller-package-linux-smoke", [
		"scripts/package_controller.sh",
		"package_controller_test.sh",
		"controller_archive_root_files_test.sh",
	]);
	const windows = requireJob(jobs, "controller-package-windows-smoke");
	requireNeeds(windows, "controller-package-windows-smoke", [
		"controller-rust",
		"controller-web",
	]);
	requireText(windows, "controller-package-windows-smoke", [
		"scripts/package_controller.ps1",
		`videnoa-controller-v${String.fromCharCode(36)}{version}-windows-x86_64.zip`,
	]);
	const image = requireJob(jobs, "controller-docker-smoke");
	requireNeeds(image, "controller-docker-smoke", [
		"controller-rust",
		"controller-web",
	]);
	requireText(image, "controller-docker-smoke", [
		"docker build -f Dockerfile.controller",
		"scripts/check_controller_container.sh videnoa-controller:ci --all",
	]);
}
