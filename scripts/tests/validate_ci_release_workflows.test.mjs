#!/usr/bin/env node

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
	loadWorkflow,
	validateReleaseWorkflow,
	validateRepositoryWorkflows,
	validateUnitWorkflow,
	WorkflowContractError,
} from "../validate_ci_release_workflows.mjs";

const repoRoot = path.resolve(
	path.dirname(fileURLToPath(import.meta.url)),
	"../..",
);
const unitPath = path.join(repoRoot, ".github/workflows/unittest.yaml");
const releasePath = path.join(repoRoot, ".github/workflows/release.yaml");

function expectContractFailure(name, callback, expected) {
	assert.throws(callback, (error) => {
		assert.ok(
			error instanceof WorkflowContractError,
			`${name}: unexpected error type`,
		);
		assert.match(
			error.message,
			expected,
			`${name}: unexpected failure message`,
		);
		return true;
	});
	console.log(`[workflow-contracts][negative] ${name}: PASS`);
}

validateRepositoryWorkflows(repoRoot);
console.log("[workflow-contracts][positive] complete CI/release matrix: PASS");

{
	const workflow = structuredClone(loadWorkflow(releasePath));
	const summary = workflow.jobs["release-verify"].steps.find((step) => step.run?.includes("GITHUB_STEP_SUMMARY"));
	assert.ok(summary, "release-verify: missing step summary");
	summary.run = summary.run.replace("\\`${RELEASE_TAG}", "\\\\`${RELEASE_TAG}");
	expectContractFailure("double-escaped backticks run as commands", () => validateReleaseWorkflow(workflow), /release-verify.*single backslash/);
}
{
	const workflow = structuredClone(loadWorkflow(releasePath));
	const step = workflow.jobs["release-skipped"].steps[0];
	step.run = step.run.replace("${RELEASE_TAG}", "${{ needs.version-gate.outputs.tag }}");
	expectContractFailure("release-skipped interpolates outputs into run", () => validateReleaseWorkflow(workflow), /release-skipped.*env/);
}

{
	const workflow = structuredClone(loadWorkflow(unitPath));
	workflow.jobs["controller-fault-load"].steps = workflow.jobs[
		"controller-fault-load"
	].steps.filter(
		(step) => step.name !== "Run production Argon2 executor contention regression",
	);
	expectContractFailure(
		"production Argon2 contention coverage omitted",
		() => validateUnitWorkflow(workflow),
		/auth_contention/,
	);
}

{
	const workflow = structuredClone(loadWorkflow(unitPath));
	delete workflow.jobs["docker-build-smoke"];
	expectContractFailure(
		"existing package break",
		() => validateUnitWorkflow(workflow),
		/missing required job: docker-build-smoke/,
	);
}

{
	const workflow = structuredClone(loadWorkflow(unitPath));
	const buildStep = workflow.jobs["controller-docker-smoke"].steps.find(
		(step) => step.name === "Build Controller image",
	);
	assert.ok(buildStep, "controller-docker-smoke: missing image build step");
	buildStep.run = "docker build -t videnoa-controller:ci .";
	expectContractFailure(
		"missing Controller Dockerfile",
		() => validateUnitWorkflow(workflow),
		/Dockerfile.controller/,
	);
}

{
	const workflow = structuredClone(loadWorkflow(unitPath));
	workflow.jobs["controller-rust"].steps = workflow.jobs[
		"controller-rust"
	].steps.filter((step) => step.name !== "Build Controller web assets");
	expectContractFailure(
		"Controller Rust assets omitted",
		() => validateUnitWorkflow(workflow),
		/npm run build/,
	);
}

{
	const workflow = structuredClone(loadWorkflow(releasePath));
	workflow.jobs["version-gate"].steps[1].run = workflow.jobs[
		"version-gate"
	].steps[1].run.replace(
		'"controller": Path("crates/controller/Cargo.toml"),',
		"",
	);
	expectContractFailure(
		"Controller version mismatch gate removed",
		() => validateReleaseWorkflow(workflow),
		/crates\/controller\/Cargo.toml/,
	);
}

{
	const workflow = structuredClone(loadWorkflow(releasePath));
	workflow.jobs["github-release"].steps.at(-1).with.files = workflow.jobs[
		"github-release"
	].steps
		.at(-1)
		.with.files.replace(/^.*videnoa-controller.*linux.*\n/m, "");
	expectContractFailure(
		"missing Controller archive",
		() => validateReleaseWorkflow(workflow),
		/linux-x86_64\.tar\.gz/,
	);
}

{
	const workflow = structuredClone(loadWorkflow(releasePath));
	const controllerBuild = workflow.jobs["dockerhub-publish"].steps.find(
		(step) => step.with?.file === "Dockerfile.controller",
	);
	assert.ok(controllerBuild, "dockerhub-publish: missing Controller build step");
	controllerBuild.with.tags = "controlnet/videnoa-controller:latest";
	expectContractFailure(
		"missing Controller version tag",
		() => validateReleaseWorkflow(workflow),
		/videnoa-controller:\$\{\{/,
	);
}

{
	const workflow = structuredClone(loadWorkflow(unitPath));
	workflow.jobs["controller-package-linux-smoke"].steps[4].run = "true";
	expectContractFailure(
		"forbidden GPU content check removed",
		() => validateUnitWorkflow(workflow),
		/package_controller_test\.sh/,
	);
}

{
	const workflow = structuredClone(loadWorkflow(unitPath));
	const archiveStep = workflow.jobs["package-linux64-smoke"].steps.find(
		(step) => step.name === "Create split archive (2000MB volumes)",
	);
	archiveStep.run = archiveStep.run.replace(
		"scripts/package_dist_archive.sh create",
		"7z a -t7z -v2000m",
	);
	expectContractFailure(
		"legacy Linux archive helper bypassed",
		() => validateUnitWorkflow(workflow),
		/scripts\/package_dist_archive\.sh create/,
	);
}

{
	const workflow = structuredClone(loadWorkflow(releasePath));
	const verifyStep = workflow.jobs["package-linux64"].steps.find(
		(step) => step.name === "Validate archive root layout",
	);
	verifyStep.run = "7z l $RUNNER_TEMP/videnoa-linux64-release.7z";
	expectContractFailure(
		"release Linux archive helper bypassed",
		() => validateReleaseWorkflow(workflow),
		/scripts\/package_dist_archive\.sh verify/,
	);
}

for (const [job, text, expected] of [
	["package-linux64-smoke", "2000m 0", /2000m 0/],
	["package-win64-smoke", "-mx=0", /-mx=0/],
	["package-win64-smoke", "7z t $firstVolume", /7z t/],
]) {
	const workflow = structuredClone(loadWorkflow(unitPath));
	const step = workflow.jobs[job].steps.find((step) => step.run?.includes(text));
	assert.ok(step, `${job}: missing expected smoke step`);
	step.run = step.run.replace(text, "");
	expectContractFailure(
		`${job}: archive speed/integrity contract omitted (${text})`,
		() => validateUnitWorkflow(workflow),
		expected,
	);
}

for (const target of ["D:/actions/package-target", "/tmp/package-target", "${{ runner.temp }}/package-target"]) {
	const workflow = structuredClone(loadWorkflow(unitPath));
	const cache = workflow.jobs["package-win64-smoke"].steps.find((step) => step.uses?.startsWith("Swatinem/rust-cache@"));
	cache.with.workspaces = `. -> ${target}`;
	expectContractFailure("absolute cache mapping", () => validateUnitWorkflow(workflow), /cache target must be relative/);
}
{
	const workflow = structuredClone(loadWorkflow(unitPath));
	workflow.jobs["package-win64-smoke"].steps.find((step) => step.name === "Build package bundle").env.CARGO_TARGET_DIR = "${{ runner.temp }}/different-target";
	expectContractFailure("cache/build directory mismatch", () => validateUnitWorkflow(workflow), /cache and Cargo target directories differ/);
}
{
	const workflow = structuredClone(loadWorkflow(unitPath));
	workflow.jobs["web-build-check"].steps = workflow.jobs["web-build-check"].steps.filter((step) => !step.uses?.startsWith("actions/upload-artifact@"));
	expectContractFailure("missing verified frontend artifact", () => validateUnitWorkflow(workflow), /upload-artifact/);
}

for (const [label, command] of [["lint", "npm run lint"], ["tests", "npm test"]]) {
	const workflow = structuredClone(loadWorkflow(unitPath));
	workflow.jobs["web-build-check"].steps = workflow.jobs["web-build-check"].steps.filter((step) => !step.run?.startsWith(command));
	expectContractFailure(`Worker web ${label} not run`, () => validateUnitWorkflow(workflow), new RegExp(`web-build-check is missing contract: ${command}`));
}

// Hygiene contracts: timeouts, SHA-pinned actions, toolchain inputs, and --locked cargo calls.
{
	const workflow = structuredClone(loadWorkflow(unitPath));
	delete workflow.jobs["rust-tests"]["timeout-minutes"];
	expectContractFailure("job without timeout", () => validateUnitWorkflow(workflow), /rust-tests must set timeout-minutes/);
}
{
	const workflow = structuredClone(loadWorkflow(releasePath));
	delete workflow.jobs["package-linux64"]["timeout-minutes"];
	expectContractFailure("release job without timeout", () => validateReleaseWorkflow(workflow), /package-linux64 must set timeout-minutes/);
}
{
	const workflow = structuredClone(loadWorkflow(unitPath));
	workflow.jobs["web-build-check"].steps[0].uses = "actions/checkout@v5";
	expectContractFailure("action pinned to a mutable tag", () => validateUnitWorkflow(workflow), /must pin actions\/checkout@v5 to a commit SHA/);
}
{
	const workflow = structuredClone(loadWorkflow(releasePath));
	const publish = workflow.jobs["github-release"].steps.at(-1);
	publish.uses = publish.uses.replace(/@[0-9a-f]{40}$/, "@v3");
	expectContractFailure("release action pinned to a mutable tag", () => validateReleaseWorkflow(workflow), /softprops\/action-gh-release@v3 to a commit SHA/);
}
for (const [workflowPath, job, validate] of [
	[unitPath, "workspace-quality", validateUnitWorkflow],
	[releasePath, "package-linux64", validateReleaseWorkflow],
]) {
	const workflow = structuredClone(loadWorkflow(workflowPath));
	const toolchain = workflow.jobs[job].steps.find((step) => step.uses?.startsWith("dtolnay/rust-toolchain@"));
	assert.ok(toolchain, `${job}: missing Rust toolchain step`);
	toolchain.with = { ...toolchain.with, toolchain: "1.100.0" };
	expectContractFailure(`${job} passes an undeclared toolchain input`, () => validate(workflow), new RegExp(`${job} must not pass toolchain`));
}
{
	const workflow = structuredClone(loadWorkflow(releasePath));
	const publish = workflow.jobs["github-release"].steps.find((step) => step.name === "Publish GitHub Release");
	assert.ok(publish, "github-release: missing Publish GitHub Release step");
	delete publish.with.preserve_order;
	expectContractFailure("release assets uploaded in parallel", () => validateReleaseWorkflow(workflow), /github-release.*preserve_order: true/);
}
{
	const workflow = structuredClone(loadWorkflow(unitPath));
	const cargoStep = workflow.jobs["rust-tests"].steps.find((step) => step.run?.includes("cargo test --locked -p videnoa-core"));
	assert.ok(cargoStep, "rust-tests: missing Cargo test step");
	cargoStep.run = cargoStep.run.replace("cargo test --locked -p videnoa-core", "cargo test -p videnoa-core");
	expectContractFailure("cargo test without --locked", () => validateUnitWorkflow(workflow), /rust-tests must run cargo with --locked/);
}
{
	const workflow = structuredClone(loadWorkflow(unitPath));
	const clippy = workflow.jobs["workspace-quality"].steps.find((step) => step.run?.includes("cargo clippy --locked --workspace"));
	assert.ok(clippy, "workspace-quality: missing workspace Clippy step");
	clippy.run = "cargo clippy --locked --workspace -- -D warnings";
	expectContractFailure("workspace Clippy skips test targets", () => validateUnitWorkflow(workflow), /workspace-quality.*--all-targets/);
}
{
	const workflow = structuredClone(loadWorkflow(unitPath));
	workflow.jobs["workspace-quality"].steps = workflow.jobs["workspace-quality"].steps.filter((step) => !step.uses?.startsWith("EmbarkStudios/cargo-deny-action@"));
	expectContractFailure("advisory check omitted", () => validateUnitWorkflow(workflow), /workspace-quality.*cargo-deny-action/);
}
{
	const workflow = structuredClone(loadWorkflow(unitPath));
	const deny = workflow.jobs["workspace-quality"].steps.find((step) => step.uses?.startsWith("EmbarkStudios/cargo-deny-action@"));
	assert.ok(deny, "workspace-quality: missing cargo-deny step");
	deny.with.command = "check advisories";
	expectContractFailure("license check omitted", () => validateUnitWorkflow(workflow), /workspace-quality.*check advisories licenses/);
}
{
	const workflow = structuredClone(loadWorkflow(releasePath));
	workflow.jobs["dockerhub-publish"].needs = ["version-gate", "quality-gate"];
	expectContractFailure(
		"dockerhub-publish publishes before packaging finishes",
		() => validateReleaseWorkflow(workflow),
		/dockerhub-publish must need package-linux64/,
	);
}
{
	const workflow = structuredClone(loadWorkflow(releasePath));
	workflow.jobs["controller-dockerhub-publish"] = {
		"timeout-minutes": 60,
		needs: ["version-gate", "quality-gate"],
		steps: [],
	};
	expectContractFailure(
		"independent controller-dockerhub-publish job can move latest alone",
		() => validateReleaseWorkflow(workflow),
		/independent controller-dockerhub-publish/,
	);
}
for (const [label, predicate] of [
	["Controller", (step) => step.with?.file === "Dockerfile.controller"],
	[
		"Worker",
		(step) =>
			step.uses?.startsWith("docker/build-push-action@") &&
			step.with?.file !== "Dockerfile.controller",
	],
]) {
	const workflow = structuredClone(loadWorkflow(releasePath));
	const buildStep = workflow.jobs["dockerhub-publish"].steps.find(predicate);
	assert.ok(buildStep, `dockerhub-publish: missing ${label} build step`);
	buildStep.with.push = true;
	expectContractFailure(
		`${label} image pushes during build before both images are built`,
		() => validateReleaseWorkflow(workflow),
		new RegExp(`dockerhub-publish: ${label} image build must set load: true and push: false`),
	);
}
{
	const workflow = structuredClone(loadWorkflow(releasePath));
	const steps = workflow.jobs["dockerhub-publish"].steps;
	const workerIdx = steps.findIndex(
		(step) =>
			step.uses?.startsWith("docker/build-push-action@") &&
			step.with?.file !== "Dockerfile.controller",
	);
	assert.ok(workerIdx >= 0, "dockerhub-publish: missing Worker build step");
	steps.splice(workerIdx, 0, {
		name: "Premature push",
		run: 'docker push "controlnet/videnoa-controller:latest"',
	});
	expectContractFailure(
		"docker push runs before second image finishes building",
		() => validateReleaseWorkflow(workflow),
		/must not push any Docker image before both images finish building/,
	);
}

{
	const workflow = structuredClone(loadWorkflow(unitPath));
	const cargoStep = workflow.jobs["rust-tests"].steps.find((step) => step.run?.includes("cargo test --locked -p videnoa-core"));
	assert.ok(cargoStep, "rust-tests: missing Cargo test step");
	delete cargoStep.shell;
	expectContractFailure("Windows pwsh hides earlier cargo failures", () => validateUnitWorkflow(workflow), /rust-tests.*shell: bash/);
}
for (const [name, change] of [
	["Controller tests skipped on Windows", (job) => {
		job.steps = job.steps.filter((step) => !step.run?.includes("-p videnoa-controller"));
	}],
	["Controller tests limited to Linux", (job) => {
		job.steps.find((step) => step.run?.includes("-p videnoa-controller")).if = "runner.os == 'Linux'";
	}],
	["Controller tests in pwsh", (job) => {
		delete job.steps.find((step) => step.run?.includes("-p videnoa-controller")).shell;
	}],
	["Windows dropped from the Rust test matrix", (job) => {
		job.strategy.matrix.os = ["ubuntu-latest"];
	}],
]) {
	const workflow = structuredClone(loadWorkflow(unitPath));
	change(workflow.jobs["rust-tests"]);
	expectContractFailure(name, () => validateUnitWorkflow(workflow), /rust-tests: (must run cargo test --locked -p videnoa-controller --lib on Windows|the matrix must include windows-latest)/);
}
for (const name of ["package-linux64-smoke", "package-win64-smoke"]) {
	const workflow = structuredClone(loadWorkflow(unitPath));
	workflow.jobs[name].steps = workflow.jobs[name].steps.filter((step) => !step.run?.includes("scripts/media_tools.ps1"));
	expectContractFailure(`${name} skips the media tools check`, () => validateUnitWorkflow(workflow), new RegExp(`${name}.*media tools`));
}

for (const name of ["package-linux64", "package-win64"]) {
	const workflow = structuredClone(loadWorkflow(releasePath));
	workflow.jobs[name].steps = workflow.jobs[name].steps.filter((step) => !step.run?.includes("scripts/media_tools.ps1"));
	expectContractFailure(`release ${name} skips the media tools check`, () => validateReleaseWorkflow(workflow), new RegExp(`${name}.*media tools`));
}
{
	const workflow = structuredClone(loadWorkflow(releasePath));
	const archive = workflow.jobs["package-win64"].steps.find((step) => step.run?.includes("7z a"));
	assert.ok(archive, "package-win64: missing 7z archive step");
	archive.run = archive.run.replaceAll("$LASTEXITCODE", "$null");
	expectContractFailure("release Windows archive ignores 7z failures", () => validateReleaseWorkflow(workflow), /package-win64.*7z/);
}
{
	const workflow = structuredClone(loadWorkflow(releasePath));
	const verifyStep = workflow.jobs["package-win64"].steps.find(
		(step) => step.name === "Validate archive root layout",
	);
	assert.ok(verifyStep, "package-win64: missing Validate archive root layout step");
	verifyStep.run = verifyStep.run.replace(/7z t \$firstVolume[\s\S]*?(?=\$listing)/, "");
	expectContractFailure(
		"release Windows archive skips 7z t integrity check",
		() => validateReleaseWorkflow(workflow),
		/package-win64: archive verification must run 7z t \$firstVolume/,
	);
}
for (const [workflowPath, job, validate] of [
	[releasePath, "package-win64", validateReleaseWorkflow],
	[unitPath, "package-win64-smoke", validateUnitWorkflow],
]) {
	{
		const workflow = structuredClone(loadWorkflow(workflowPath));
		const create = workflow.jobs[job].steps.find((step) => step.run?.includes("7z a"));
		assert.ok(create, `${job}: missing 7z archive step`);
		create.run = `Get-ChildItem -Path "$archivePath*" -ErrorAction SilentlyContinue | Remove-Item -Force\n${create.run.replaceAll("$stagedArchive", "$archivePath")}`;
		expectContractFailure(
			`${job} deletes every "<archive>*" sidecar before building`,
			() => validate(workflow),
			new RegExp(`${job}: the 7z archive step must build and test in a staging directory`),
		);
	}
	{
		const workflow = structuredClone(loadWorkflow(workflowPath));
		const verify = workflow.jobs[job].steps.find((step) => step.run?.includes("$firstVolume"));
		assert.ok(verify, `${job}: missing archive verification step`);
		const memberCheck = verify.run.indexOf("# Members follow");
		assert.ok(memberCheck > 0, `${job}: missing anchored member check`);
		verify.run = `${verify.run.slice(0, memberCheck)}if (-not ($listing -match 'videnoa[/\\\\]')) {\n  throw 'missing videnoa/ root'\n}\n`;
		expectContractFailure(
			`${job} accepts backup/videnoa/file.txt with an unanchored listing match`,
			() => validate(workflow),
			new RegExp(`${job}: archive verification must require every 7z l -slt member under the videnoa/ root`),
		);
	}
}
{
	const workflow = structuredClone(loadWorkflow(releasePath));
	const steps = workflow.jobs["dockerhub-publish"].steps;
	const loginIndex = steps.findIndex((step) => step.uses?.startsWith("docker/login-action@"));
	assert.ok(loginIndex >= 0, "dockerhub-publish: missing login step");
	const [loginStep] = steps.splice(loginIndex, 1);
	const pushIndex = steps.findIndex((step) => /\bdocker push\b/.test(step.run ?? ""));
	steps.splice(pushIndex, 0, loginStep);
	expectContractFailure(
		"DockerHub login placed after image builds",
		() => validateReleaseWorkflow(workflow),
		/must log in to DockerHub after credential preflight and before building images/,
	);
}
{
	const workflow = structuredClone(loadWorkflow(releasePath));
	const deps = workflow.jobs["package-win64"].steps.find(
		(step) => step.name === "Install dependencies",
	);
	assert.ok(deps, "package-win64: missing Install dependencies step");
	deps.run = deps.run.replace("$global:LASTEXITCODE = 0", "");
	expectContractFailure(
		"release package-win64 aria2 fallback leaks LASTEXITCODE",
		() => validateReleaseWorkflow(workflow),
		/\$global:LASTEXITCODE = 0/,
	);
}
{
	const workflow = structuredClone(loadWorkflow(unitPath));
	const deps = workflow.jobs["package-win64-smoke"].steps.find(
		(step) => step.name === "Install dependencies",
	);
	assert.ok(deps, "package-win64-smoke: missing Install dependencies step");
	deps.run = deps.run.replace("$global:LASTEXITCODE = 0", "");
	expectContractFailure(
		"package-win64-smoke aria2 fallback leaks LASTEXITCODE",
		() => validateUnitWorkflow(workflow),
		/\$global:LASTEXITCODE = 0/,
	);
}
{
	const workflow = structuredClone(loadWorkflow(unitPath));
	const wq = workflow.jobs["workspace-quality"];
	wq.steps = wq.steps.filter((step) => !step.run?.includes("cargo test --locked -p videnoa-desktop"));
	expectContractFailure(
		"videnoa-desktop tests omitted from workspace-quality",
		() => validateUnitWorkflow(workflow),
		/cargo test --locked -p videnoa-desktop/,
	);
}
{
	const workflow = structuredClone(loadWorkflow(unitPath));
	const desktopStep = workflow.jobs["workspace-quality"].steps.find((step) =>
		step.run?.includes("cargo test --locked -p videnoa-desktop"),
	);
	assert.ok(desktopStep, "workspace-quality: missing videnoa-desktop test step");
	delete desktopStep.env;
	expectContractFailure(
		"videnoa-desktop tests omit VIDENOA_WEB_PREBUILT",
		() => validateUnitWorkflow(workflow),
		/VIDENOA_WEB_PREBUILT=1/,
	);
}

{
	const workflow = structuredClone(loadWorkflow(releasePath));
	const gateStep = workflow.jobs["version-gate"].steps[1];
	gateStep.run = gateStep.run.replace(
		/if probe\.returncode == 0:[\s\S]*?raise SystemExit\([\s\S]*?\)/,
		'publish = "false" if probe.returncode == 0 else "true"',
	);
	expectContractFailure(
		"version-gate treats any ls-remote error as tag absent",
		() => validateReleaseWorkflow(workflow),
		/version-gate.*exit-code returns 2/,
	);
}

{
	const workflow = loadWorkflow(releasePath);
	const gateStep = workflow.jobs["version-gate"].steps.find(
		(step) => step.id === "gate",
	);
	assert.ok(gateStep?.run, "version-gate: missing gate step script");
	const match = gateStep.run.match(/python - <<'PY'\n([\s\S]*?)\nPY\s*$/);
	assert.ok(match, "version-gate: missing inline Python script");
	const script = match[1];

	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "videnoa-version-gate-"));
	try {
		const binDir = path.join(tmpDir, "bin");
		fs.mkdirSync(binDir);
		const fakeGit = path.join(binDir, "git");
		fs.writeFileSync(
			fakeGit,
			[
				"#!/bin/sh",
				'if [ "$1" = "ls-remote" ]; then',
				'  echo "simulated ls-remote stderr" >&2',
				'  exit "$FAKE_LS_REMOTE_EXIT"',
				"fi",
				"exit 0",
				"",
			].join("\n"),
			{ mode: 0o755 },
		);

		const pythonBin =
			spawnSync("python3", ["--version"]).status === 0 ? "python3" : "python";
		const runGate = (exitCode) => {
			const outputFile = path.join(tmpDir, `github-output-${exitCode}.txt`);
			fs.writeFileSync(outputFile, "");
			const res = spawnSync(pythonBin, ["-c", script], {
				cwd: repoRoot,
				encoding: "utf8",
				env: {
					...process.env,
					PATH: `${binDir}${path.delimiter}${process.env.PATH ?? ""}`,
					GITHUB_EVENT_NAME: "push",
					GITHUB_REF: "refs/heads/master",
					FORCE_PUBLISH: "false",
					GITHUB_OUTPUT: outputFile,
					FAKE_LS_REMOTE_EXIT: String(exitCode),
				},
			});
			const output = fs.readFileSync(outputFile, "utf8");
			return { res, output };
		};

		const existing = runGate(0);
		assert.equal(existing.res.status, 0, existing.res.stderr);
		assert.match(existing.output, /^publish=false$/m);

		const absent = runGate(2);
		assert.equal(absent.res.status, 0, absent.res.stderr);
		assert.match(absent.output, /^publish=true$/m);

		for (const failureCode of [1, 128]) {
			const failed = runGate(failureCode);
			assert.notEqual(
				failed.res.status,
				0,
				`version-gate must fail when git ls-remote exits ${failureCode}`,
			);
			assert.doesNotMatch(
				failed.output,
				/^publish=true$/m,
				`version-gate must not set publish=true when git ls-remote exits ${failureCode}`,
			);
		}
		console.log(
			"[workflow-contracts][behavioral] version-gate git ls-remote exit codes (0, 2, 1, 128): PASS",
		);
	} finally {
		fs.rmSync(tmpDir, { recursive: true, force: true });
	}
}

console.log(
	"[workflow-contracts] all positive and negative workflow contracts passed",
);
