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
			"Dockerfile.controller",
			`controlnet/videnoa-controller:${expression("needs.version-gate.outputs.version")}`,
			"controlnet/videnoa-controller:latest",
			"DOCKERHUB_USERNAME",
			"DOCKERHUB_TOKEN",
		],
	};
	for (const [name, contracts] of Object.entries(legacy)) {
		const job = requireJob(jobs, name);
		requireNeeds(job, name, ["version-gate", "quality-gate"]);
		requireText(job, name, contracts);
	}
	// Docker `latest` must not move unless every release archive was built, and
	// neither image may be pushed until both images have built successfully.
	requireValue(
		jobs["controller-dockerhub-publish"] === undefined,
		"release must not split Docker pushes into an independent controller-dockerhub-publish job",
	);
	const dockerPublish = requireJob(jobs, "dockerhub-publish");
	requireNeeds(dockerPublish, "dockerhub-publish", packagingJobs);
	const dockerSteps = dockerPublish.steps ?? [];
	const preflightIndex = dockerSteps.findIndex(
		(step) => step.name === "Preflight DockerHub credentials",
	);
	const loginIndex = dockerSteps.findIndex((step) =>
		step.uses?.startsWith("docker/login-action@"),
	);
	const controllerBuildIndex = dockerSteps.findIndex(
		(step) =>
			step.uses?.startsWith("docker/build-push-action@") &&
			step.with?.file === "Dockerfile.controller",
	);
	const workerBuildIndex = dockerSteps.findIndex(
		(step) =>
			step.uses?.startsWith("docker/build-push-action@") &&
			step.with?.file !== "Dockerfile.controller",
	);
	requireValue(
		controllerBuildIndex >= 0 && workerBuildIndex >= 0,
		"dockerhub-publish must build both Worker and Controller Docker images",
	);
	const firstBuildIndex = Math.min(controllerBuildIndex, workerBuildIndex);
	requireValue(
		preflightIndex >= 0 &&
			loginIndex > preflightIndex &&
			loginIndex < firstBuildIndex,
		"dockerhub-publish must log in to DockerHub after credential preflight and before building images",
	);
	for (const [label, index] of [
		["Controller", controllerBuildIndex],
		["Worker", workerBuildIndex],
	]) {
		const step = dockerSteps[index];
		requireValue(
			step.with?.push === false && step.with?.load === true,
			`dockerhub-publish: ${label} image build must set load: true and push: false so neither image pushes before both build`,
		);
	}
	const lastBuildIndex = Math.max(controllerBuildIndex, workerBuildIndex);
	for (let i = 0; i <= lastBuildIndex; i++) {
		const step = dockerSteps[i];
		requireValue(
			step.with?.push !== true && !/\bdocker push\b/.test(step.run ?? ""),
			"dockerhub-publish must not push any Docker image before both images finish building",
		);
	}
	const pushSteps = dockerSteps
		.map((step, index) => ({ step, index }))
		.filter(({ step }) => /\bdocker push\b/.test(step.run ?? ""));
	requireValue(
		pushSteps.length > 0 &&
			pushSteps.every(({ index }) => index > lastBuildIndex),
		"dockerhub-publish must push Docker images only after both image builds complete",
	);
	const pushScript = pushSteps.map(({ step }) => step.run).join("\n");
	const distVersion = `${String.fromCharCode(36)}{DIST_VERSION}`;
	for (const imageRef of [
		`controlnet/videnoa:${distVersion}`,
		"controlnet/videnoa:latest",
		`controlnet/videnoa-controller:${distVersion}`,
		"controlnet/videnoa-controller:latest",
	]) {
		requireValue(
			pushScript.includes(imageRef),
			`dockerhub-publish push step is missing ${imageRef}`,
		);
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
	const winArchiveVerify = jobs["package-win64"].steps.find(
		(step) => step.name === "Validate archive root layout",
	);
	const testPos = winArchiveVerify?.run?.indexOf("7z t $firstVolume") ?? -1;
	const listPos = winArchiveVerify?.run?.indexOf("7z l $firstVolume") ?? -1;
	requireValue(
		testPos >= 0 &&
			listPos > testPos &&
			winArchiveVerify.run.slice(testPos, listPos).includes("$LASTEXITCODE"),
		"package-win64: Validate archive root layout must run 7z t $firstVolume and check $LASTEXITCODE before listing",
	);
	const winDeps = jobs["package-win64"].steps.find(
		(step) => step.name === "Install dependencies",
	);
	requireValue(
		winDeps?.run?.includes("$global:LASTEXITCODE = 0"),
		"package-win64: Install dependencies must reset $global:LASTEXITCODE = 0 on aria2 fallback",
	);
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
	const release = requireJob(jobs, "github-release");
	requireNeeds(release, "github-release", [
		"package-linux64",
		"package-win64",
		"dockerhub-publish",
		"package-controller-linux",
		"package-controller-windows",
	]);
	requireText(release, "github-release", [
		`videnoa-linux64-${expression("env.DIST_VERSION")}.7z*`,
		`videnoa-win64-${expression("env.DIST_VERSION")}.7z*`,
		`videnoa-controller-v${expression("env.DIST_VERSION")}-linux-x86_64.tar.gz`,
		`videnoa-controller-v${expression("env.DIST_VERSION")}-windows-x86_64.zip`,
		'fail_on_unmatched_files":true',
	]);
	// Parallel uploads of the multi-GB archives can time out from inactivity.
	const publishStep = release.steps.find(
		(step) => step.name === "Publish GitHub Release",
	);
	requireValue(
		publishStep?.with?.preserve_order === true,
		"github-release: Publish GitHub Release must set preserve_order: true to upload assets sequentially",
	);
	const verify = requireJob(jobs, "release-verify");
	requireNeeds(verify, "release-verify", [
		"version-gate",
		"github-release",
		"dockerhub-publish",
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
