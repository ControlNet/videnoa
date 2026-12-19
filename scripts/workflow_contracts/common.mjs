import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(
	path.dirname(fileURLToPath(import.meta.url)),
	"../..",
);
const require = createRequire(
	path.join(repoRoot, "controller-web/package.json"),
);
const yaml = require("js-yaml");

export class WorkflowContractError extends Error {}

export const expression = (value) => `${String.fromCharCode(36)}{{ ${value} }}`;

function fail(message) {
	throw new WorkflowContractError(message);
}

export function requireValue(condition, message) {
	if (!condition) fail(message);
}

function asList(value) {
	if (value === undefined) return [];
	return Array.isArray(value) ? value : [value];
}

export function requireJob(jobs, name) {
	const job = jobs[name];
	requireValue(job !== undefined, `missing required job: ${name}`);
	return job;
}

export function requireNeeds(job, jobName, expected) {
	const actual = new Set(asList(job.needs));
	for (const dependency of expected) {
		requireValue(actual.has(dependency), `${jobName} must need ${dependency}`);
	}
}

export function requireText(job, jobName, expected) {
	const text = JSON.stringify(job);
	for (const value of expected) {
		requireValue(
			text.includes(value),
			`${jobName} is missing contract: ${value}`,
		);
	}
}

const PINNED_ACTION = /^[^@\s]+@[0-9a-f]{40}$/;

/**
 * Every job must have a timeout (reusable-workflow calls cannot), every
 * third-party action must be pinned to a full commit SHA, and every direct
 * cargo build/test/clippy invocation must use the committed lockfile.
 * dtolnay/rust-toolchain is pinned to a version branch, which fixes the
 * toolchain itself and declares no `toolchain` input.
 */
export function validateJobHygiene(jobs, workflowName) {
	for (const [jobName, job] of Object.entries(jobs)) {
		if (job.uses === undefined) {
			requireValue(
				Number.isInteger(job["timeout-minutes"]) && job["timeout-minutes"] > 0,
				`${workflowName}.${jobName} must set timeout-minutes`,
			);
		}
		for (const step of job.steps ?? []) {
			if (typeof step.uses === "string" && !step.uses.startsWith("./")) {
				requireValue(
					PINNED_ACTION.test(step.uses),
					`${workflowName}.${jobName} must pin ${step.uses} to a commit SHA`,
				);
				requireValue(
					!step.uses.startsWith("dtolnay/rust-toolchain@") ||
						step.with?.toolchain === undefined,
					`${workflowName}.${jobName} must not pass toolchain to version-pinned dtolnay/rust-toolchain`,
				);
			}
			if (typeof step.run !== "string") continue;
			// Inside double quotes bash reads \\` as a backslash plus a command substitution.
			requireValue(
				!step.run.includes("\\\\`"),
				`${workflowName}.${jobName} must escape backticks with a single backslash`,
			);
			for (const line of step.run.split("\n")) {
				if (!/\bcargo (test|clippy|build)\b/.test(line)) continue;
				requireValue(
					line.includes("--locked"),
					`${workflowName}.${jobName} must run cargo with --locked: ${line.trim()}`,
				);
			}
		}
	}
}

/**
 * Windows archive steps build and test the archive in a staging directory,
 * replace only the archive and its numbered volumes, and require every
 * `7z l -slt` member to sit under the single videnoa/ root.
 */
export function validateWindowsArchiveSteps(job, jobName) {
	const steps = job.steps ?? [];
	const create = steps.find((step) => step.run?.includes("7z a"));
	requireValue(
		create?.run.includes("$LASTEXITCODE"),
		`${jobName}: the 7z archive step must check $LASTEXITCODE`,
	);
	requireValue(
		create.run.includes("7z a -t7z") &&
			create.run.includes("$stagedArchive 'videnoa'") &&
			create.run.includes('7z t "$stagedArchive.001"') &&
			create.run.includes("(\\.[0-9]{3,})?$") &&
			!create.run.includes('"$archivePath*"'),
		`${jobName}: the 7z archive step must build and test in a staging directory and replace only the archive and its numbered volumes`,
	);
	requireValue(
		/\bfinally \{\s*(#[^\n]*\s*)?if \(Test-Path -LiteralPath \$stageDir\) \{\s*Remove-Item -LiteralPath \$stageDir -Recurse -Force\s*\}\s*\}\s*$/.test(create.run),
		`${jobName}: the 7z archive step must remove the staging directory in a finally block`,
	);
	const verify = steps.find((step) => step.run?.includes("$firstVolume"));
	const run = verify?.run ?? "";
	const testPos = run.indexOf("7z t $firstVolume");
	const listPos = run.indexOf("7z l -slt $firstVolume");
	requireValue(
		testPos >= 0 &&
			listPos > testPos &&
			run.slice(testPos, listPos).includes("$LASTEXITCODE"),
		`${jobName}: archive verification must run 7z t $firstVolume and check $LASTEXITCODE before 7z l -slt $firstVolume`,
	);
	requireValue(
		run.includes("'----------'") &&
			run.includes("-notmatch '^videnoa[/\\\\]'") &&
			!run.includes("-match 'videnoa["),
		`${jobName}: archive verification must require every 7z l -slt member under the videnoa/ root`,
	);
}

export function validateGraph(jobs, workflowName) {
	for (const [jobName, job] of Object.entries(jobs)) {
		for (const dependency of asList(job.needs)) {
			requireValue(
				jobs[dependency] !== undefined,
				`${workflowName}.${jobName} needs missing job ${dependency}`,
			);
		}
	}
	const visiting = new Set();
	const visited = new Set();
	function visit(jobName) {
		if (visiting.has(jobName))
			fail(`${workflowName} contains a dependency cycle at ${jobName}`);
		if (visited.has(jobName)) return;
		visiting.add(jobName);
		for (const dependency of asList(jobs[jobName].needs)) visit(dependency);
		visiting.delete(jobName);
		visited.add(jobName);
	}
	for (const jobName of Object.keys(jobs)) visit(jobName);
}

export function loadWorkflow(filePath) {
	const parsed = yaml.load(fs.readFileSync(filePath, "utf8"));
	requireValue(
		parsed && typeof parsed === "object",
		`${filePath} must contain a YAML mapping`,
	);
	requireValue(
		parsed.jobs && typeof parsed.jobs === "object",
		`${filePath} must define jobs`,
	);
	return parsed;
}
