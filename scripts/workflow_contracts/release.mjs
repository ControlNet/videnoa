import {
	expression,
	requireJob,
	requireNeeds,
	requireText,
	requireValue,
	validateGraph,
	validateJobHygiene,
} from "./common.mjs";

const releaseVersion = `${String.fromCharCode(36)}{RELEASE_VERSION}`;
const packagingJobs = [
	"package-linux64",
	"package-win64",
	"package-controller-linux",
	"package-controller-windows",
];

export function validateReleaseWorkflow(workflow) {
	const jobs = workflow.jobs;
	validateGraph(jobs, "release");
	validateJobHygiene(jobs, "release");
	const versionGate = requireJob(jobs, "version-gate");
	requireText(versionGate, "version-gate", [
		"crates/controller/Cargo.toml",
		"Version mismatch detected across crates",
		"Workspace version is not semver",
		"ls-remote",
		"--exit-code",
	]);
	const gateScript = versionGate.steps
		.map((step) => step.run ?? "")
		.join("\n");
	requireValue(
		/if\s+probe\.returncode\s*==\s*0:[\s\S]*?elif\s+probe\.returncode\s*==\s*2:[\s\S]*?else:[\s\S]*?raise\s+SystemExit/.test(
			gateScript,
		),
		"version-gate must publish only when git ls-remote --exit-code returns 2 and fail otherwise",
	);
	for (const step of requireJob(jobs, "release-skipped").steps) {
		requireValue(
			!step.run?.includes("${{"),
			"release-skipped must pass job outputs through env, not run interpolation",
		);
	}
	const quality = requireJob(jobs, "quality-gate");
	requireNeeds(quality, "quality-gate", ["version-gate"]);
	requireText(quality, "quality-gate", [
		"./.github/workflows/unittest.yaml",
		'run_packaging_checks":true',
	]);
	const legacy = {
		"package-linux64": [
			`videnoa-linux64-${expression("needs.version-gate.outputs.version")}.7z`,
			"scripts/package_dist_archive.sh create",
			"scripts/package_dist_archive.sh verify",
			"$HOME/.cargo/registry",
			"actions/upload-artifact@",
		],
		"package-win64": [
			`videnoa-win64-${expression("needs.version-gate.outputs.version")}.7z`,
			"actions/upload-artifact@",
		],
		"dockerhub-publish": [
			`controlnet/videnoa:${expression("needs.version-gate.outputs.version")}`,
			"controlnet/videnoa:latest",
			"DOCKERHUB_USERNAME",
			"DOCKERHUB_TOKEN",
		],
	};
	for (const [name, contracts] of Object.entries(legacy)) {
		const job = requireJob(jobs, name);
		requireNeeds(job, name, ["version-gate", "quality-gate"]);
		requireText(job, name, contracts);
	}
	// Docker `latest` must not move unless every release archive was built.
	for (const name of ["dockerhub-publish", "controller-dockerhub-publish"]) {
		requireNeeds(requireJob(jobs, name), name, packagingJobs);
	}
	// Published archives must carry media tools with every encoder the UI offers (#6).
	for (const name of ["package-linux64", "package-win64"]) {
		const steps = jobs[name].steps;
		const packageIndex = steps.findIndex((step) => /scripts\/package_dist\.(sh|ps1)/.test(step.run ?? ""));
		const verifyIndex = steps.findIndex((step) => step.run?.includes("scripts/media_tools.ps1 -Verify"));
		requireValue(packageIndex >= 0 && verifyIndex > packageIndex, `${name}: must verify the bundled media tools after packaging`);
	}
	const archive = jobs["package-win64"].steps.find((step) => step.run?.includes("7z a"));
	requireValue(archive?.run.includes("$LASTEXITCODE"), "package-win64: the 7z archive step must check $LASTEXITCODE");
	const linux = requireJob(jobs, "package-controller-linux");
	requireNeeds(linux, "package-controller-linux", [
		"version-gate",
		"quality-gate",
	]);
	requireText(linux, "package-controller-linux", [
		"scripts/package_controller.sh",
		`videnoa-controller-v${expression("needs.version-gate.outputs.version")}-linux-x86_64.tar.gz`,
		"actions/upload-artifact@",
	]);
	const windows = requireJob(jobs, "package-controller-windows");
	requireNeeds(windows, "package-controller-windows", [
		"version-gate",
		"quality-gate",
	]);
	requireText(windows, "package-controller-windows", [
		"scripts/package_controller.ps1",
		`videnoa-controller-v${expression("needs.version-gate.outputs.version")}-windows-x86_64.zip`,
		"actions/upload-artifact@",
	]);
	const controllerDocker = requireJob(jobs, "controller-dockerhub-publish");
	requireNeeds(controllerDocker, "controller-dockerhub-publish", [
		"version-gate",
		"quality-gate",
	]);
	requireText(controllerDocker, "controller-dockerhub-publish", [
		"Dockerfile.controller",
		`controlnet/videnoa-controller:${expression("needs.version-gate.outputs.version")}`,
		"controlnet/videnoa-controller:latest",
		"DOCKERHUB_USERNAME",
		"DOCKERHUB_TOKEN",
	]);
	const release = requireJob(jobs, "github-release");
	requireNeeds(release, "github-release", [
		"package-linux64",
		"package-win64",
		"dockerhub-publish",
		"package-controller-linux",
		"package-controller-windows",
		"controller-dockerhub-publish",
	]);
	requireText(release, "github-release", [
		`videnoa-linux64-${expression("env.DIST_VERSION")}.7z*`,
		`videnoa-win64-${expression("env.DIST_VERSION")}.7z*`,
		`videnoa-controller-v${expression("env.DIST_VERSION")}-linux-x86_64.tar.gz`,
		`videnoa-controller-v${expression("env.DIST_VERSION")}-windows-x86_64.zip`,
		'fail_on_unmatched_files":true',
	]);
	const verify = requireJob(jobs, "release-verify");
	requireNeeds(verify, "release-verify", [
		"version-gate",
		"github-release",
		"dockerhub-publish",
		"controller-dockerhub-publish",
	]);
	requireText(verify, "release-verify", [
		"expected_linux_part0",
		"expected_win_part0",
		`videnoa-controller-v${releaseVersion}-linux-x86_64.tar.gz`,
		`videnoa-controller-v${releaseVersion}-windows-x86_64.zip`,
		`docker pull controlnet/videnoa:${releaseVersion}`,
		"docker pull controlnet/videnoa:latest",
		`docker pull controlnet/videnoa-controller:${releaseVersion}`,
		"docker pull controlnet/videnoa-controller:latest",
	]);
}
