import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { submitJob, submitJobWithParams } from "@/api/client";
import { i18n, initializeI18n } from "@/i18n";
import { useUIStore } from "@/stores/ui-store";
import { useWorkflowStore } from "@/stores/workflow-store";
import type { CreateJobResponse, Workflow, WorkflowPort } from "@/types";
import { BatchPanel } from "../BatchPanel";

const workflowStoreHarness = vi.hoisted(() => ({
	nodes: [] as Array<{ id: string }>,
	workflow: {
		nodes: [],
		connections: [],
		interface: { inputs: [], outputs: [] },
	} as Workflow,
}));

vi.mock("@/api/client", () => ({
	submitJob: vi.fn(),
	submitJobWithParams: vi.fn(),
}));

vi.mock("@/stores/workflow-store", () => {
	const getState = () => ({
		nodes: workflowStoreHarness.nodes,
		exportWorkflow: () => workflowStoreHarness.workflow,
	});

	const useWorkflowStoreMock = (<T,>(
		selector: (state: ReturnType<typeof getState>) => T,
	) => selector(getState())) as unknown as typeof useWorkflowStore;

	(
		useWorkflowStoreMock as unknown as {
			getState: typeof getState;
		}
	).getState = getState;

	return { useWorkflowStore: useWorkflowStoreMock };
});

vi.mock("@/components/shared/Toaster", () => ({
	toast: { success: vi.fn(), error: vi.fn(), info: vi.fn() },
}));

function makeJobResponse(id: string): CreateJobResponse {
	return {
		id,
		status: "queued",
		created_at: new Date(0).toISOString(),
	};
}

function setWorkflowInputs(inputs: WorkflowPort[]) {
	workflowStoreHarness.nodes = [{ id: "workflow-input" }];
	workflowStoreHarness.workflow = {
		nodes: [
			{
				id: "workflow-input",
				node_type: "WorkflowInput",
				params: {
					ports: inputs,
				},
			},
		],
		connections: [],
		interface: {
			inputs,
			outputs: [],
		},
	};
}

function renderBatchPanel(inputs: WorkflowPort[]) {
	setWorkflowInputs(inputs);
	useUIStore.setState({ activeModal: "batch" });

	render(
		<MemoryRouter>
			<BatchPanel />
		</MemoryRouter>,
	);
}

beforeEach(async () => {
	initializeI18n();
	await i18n.changeLanguage("en");

	// Reset, not clear: a test that stops early must not leave queued answers.
	vi.resetAllMocks();
	useUIStore.setState({ activeModal: null });
	setWorkflowInputs([]);
});

describe("BatchPanel", () => {
	it("uses workflow_inputs mode when workflow exposes interface inputs", () => {
		renderBatchPanel([{ name: "video_path", port_type: "Path" }]);

		expect(screen.getByText("Row-wise by line")).toBeInTheDocument();
		expect(
			screen.getByLabelText("video_path values (one per line)"),
		).toBeInTheDocument();
		expect(screen.queryByLabelText("Repeat count")).not.toBeInTheDocument();
	});

	it("falls back to repeat_count mode when workflow has zero inputs", () => {
		renderBatchPanel([]);

		expect(screen.getByText("Template row with repeat count")).toBeInTheDocument();
		expect(screen.getByLabelText("Repeat count")).toBeInTheDocument();
		expect(screen.queryByText(/values \(one per line\)/)).not.toBeInTheDocument();
	});

	it("follows workflow input changes and keeps the values already typed", () => {
		setWorkflowInputs([{ name: "video_path", port_type: "Path" }]);
		useUIStore.setState({ activeModal: "batch" });
		// A new element each time, so React renders the panel again.
		const panel = () => (
			<MemoryRouter>
				<BatchPanel />
			</MemoryRouter>
		);
		const view = render(panel());
		fireEvent.change(screen.getByLabelText("video_path values (one per line)"), {
			target: { value: "/videos/a.mkv" },
		});

		setWorkflowInputs([
			{ name: "video_path", port_type: "Path" },
			{ name: "label", port_type: "Str" },
		]);
		view.rerender(panel());
		expect(screen.getByLabelText("video_path values (one per line)")).toHaveValue(
			"/videos/a.mkv",
		);
		expect(screen.getByLabelText("label values (one per line)")).toHaveValue("");

		setWorkflowInputs([]);
		view.rerender(panel());
		expect(screen.getByLabelText("Repeat count")).toBeInTheDocument();
	});

	it("handles a workflow input named like an object property", async () => {
		renderBatchPanel([{ name: "constructor", port_type: "Str" }]);
		vi.mocked(submitJobWithParams)
			.mockResolvedValueOnce(makeJobResponse("job-1"))
			.mockResolvedValueOnce(makeJobResponse("job-2"));

		const field = screen.getByLabelText("constructor values (one per line)");
		expect(field).toHaveValue("");
		fireEvent.change(field, { target: { value: "first\nsecond" } });
		fireEvent.click(screen.getByRole("button", { name: "Submit Batch" }));

		await waitFor(() => {
			expect(submitJobWithParams).toHaveBeenCalledTimes(2);
		});
		const workflow = useWorkflowStore.getState().exportWorkflow();
		expect(submitJobWithParams).toHaveBeenNthCalledWith(1, workflow, { constructor: "first" });
		expect(submitJobWithParams).toHaveBeenNthCalledWith(2, workflow, { constructor: "second" });
	});

	it("blocks submit on line mismatch and makes zero API calls", async () => {
		renderBatchPanel([
			{ name: "alpha", port_type: "Str" },
			{ name: "beta", port_type: "Str" },
		]);

		fireEvent.change(screen.getByLabelText("alpha values (one per line)"), {
			target: { value: "a1\na2" },
		});
		fireEvent.change(screen.getByLabelText("beta values (one per line)"), {
			target: { value: "b1" },
		});

		fireEvent.click(screen.getByRole("button", { name: "Submit Batch" }));

		await waitFor(() => {
			expect(
				screen.getByText(/1 row has mismatched line counts across ports\./),
			).toBeInTheDocument();
		});
		expect(
			screen.getByText(/beta row 2: line count mismatch \(expected 2, got 1\)/),
		).toBeInTheDocument();
		expect(
			screen.getByText(
				/Fail-fast is enabled, submission stops at the first invalid row\./,
			),
		).toBeInTheDocument();

		expect(submitJob).not.toHaveBeenCalled();
		expect(submitJobWithParams).not.toHaveBeenCalled();
	});

	it("blocks required-empty rows with port + row diagnostics and zero API calls", async () => {
		renderBatchPanel([
			{ name: "source", port_type: "Path" },
			{ name: "count", port_type: "Int" },
		]);

		fireEvent.change(screen.getByLabelText("source values (one per line)"), {
			target: { value: "/tmp/input.mkv" },
		});
		fireEvent.change(screen.getByLabelText("count values (one per line)"), {
			target: { value: " " },
		});

		fireEvent.click(screen.getByRole("button", { name: "Submit Batch" }));

		await waitFor(() => {
			expect(screen.getByText(/1 required value is missing\./)).toBeInTheDocument();
		});
		expect(
			screen.getByText(/count row 1: required value is blank/),
		).toBeInTheDocument();
		expect(
			screen.getByText(
				/Fail-fast is enabled, submission stops at the first invalid row\./,
			),
		).toBeInTheDocument();

		expect(submitJob).not.toHaveBeenCalled();
		expect(submitJobWithParams).not.toHaveBeenCalled();
	});

	it("submits row-wise params in deterministic row order", async () => {
		renderBatchPanel([
			{ name: "title", port_type: "Str" },
			{ name: "episode", port_type: "Int" },
			{ name: "dry_run", port_type: "Bool", default_value: false },
		]);

		vi.mocked(submitJobWithParams)
			.mockResolvedValueOnce(makeJobResponse("job-1"))
			.mockResolvedValueOnce(makeJobResponse("job-2"))
			.mockResolvedValueOnce(makeJobResponse("job-3"));

		fireEvent.change(screen.getByLabelText("title values (one per line)"), {
			target: { value: "alpha\nbeta\ngamma" },
		});
		fireEvent.change(screen.getByLabelText("episode values (one per line)"), {
			target: { value: "1\n2\n3" },
		});
		fireEvent.change(screen.getByLabelText("dry_run values (one per line)"), {
			target: { value: "true\n\nfalse" },
		});

		fireEvent.click(screen.getByRole("button", { name: "Submit Batch" }));

		const workflow = useWorkflowStore.getState().exportWorkflow();

		await waitFor(() => {
			expect(submitJobWithParams).toHaveBeenCalledTimes(3);
		});
		expect(submitJob).not.toHaveBeenCalled();

		expect(submitJobWithParams).toHaveBeenNthCalledWith(1, workflow, {
			title: "alpha",
			episode: 1,
			dry_run: true,
		});
		expect(submitJobWithParams).toHaveBeenNthCalledWith(2, workflow, {
			title: "beta",
			episode: 2,
			dry_run: false,
		});
		expect(submitJobWithParams).toHaveBeenNthCalledWith(3, workflow, {
			title: "gamma",
			episode: 3,
			dry_run: false,
		});
	});

	it("fails fast when the second row submission errors and does not send third row", async () => {
		renderBatchPanel([{ name: "video_path", port_type: "Path" }]);

		vi.mocked(submitJobWithParams)
			.mockResolvedValueOnce(makeJobResponse("job-1"))
			.mockRejectedValueOnce(new Error("second row exploded"))
			.mockResolvedValueOnce(makeJobResponse("job-3"));

		fireEvent.change(screen.getByLabelText("video_path values (one per line)"), {
			target: { value: "a.mkv\nb.mkv\nc.mkv" },
		});

		fireEvent.click(screen.getByRole("button", { name: "Submit Batch" }));

		await waitFor(() => {
			expect(screen.getByText(/second row exploded/)).toBeInTheDocument();
		});
		expect(screen.getByText(/submitted 1 \/ total 3/)).toBeInTheDocument();
		expect(submitJobWithParams).toHaveBeenCalledTimes(2);
	});

	it("submits repeat mode exactly repeatCount times", async () => {
		renderBatchPanel([]);

		vi.mocked(submitJob)
			.mockResolvedValueOnce(makeJobResponse("job-1"))
			.mockResolvedValueOnce(makeJobResponse("job-2"))
			.mockResolvedValueOnce(makeJobResponse("job-3"));

		fireEvent.change(screen.getByLabelText("Repeat count"), {
			target: { value: "3" },
		});
		fireEvent.click(screen.getByRole("button", { name: "Submit Batch" }));

		const workflow = useWorkflowStore.getState().exportWorkflow();

		await waitFor(() => {
			expect(submitJob).toHaveBeenCalledTimes(3);
		});
		expect(submitJobWithParams).not.toHaveBeenCalled();
		expect(submitJob).toHaveBeenNthCalledWith(1, workflow);
		expect(submitJob).toHaveBeenNthCalledWith(2, workflow);
		expect(submitJob).toHaveBeenNthCalledWith(3, workflow);
	});

	it("guards double-click submit so only one in-flight chain runs", async () => {
		renderBatchPanel([]);

		let resolveFirst: ((value: CreateJobResponse) => void) | undefined;
		const firstCall = new Promise<CreateJobResponse>((resolve) => {
			resolveFirst = resolve;
		});
		vi.mocked(submitJob).mockReturnValue(firstCall);

		const submitButton = screen.getByRole("button", { name: "Submit Batch" });
		fireEvent.click(submitButton);
		fireEvent.click(submitButton);

		expect(submitJob).toHaveBeenCalledTimes(1);

		resolveFirst?.(makeJobResponse("job-1"));
		await waitFor(() => {
			expect(screen.getByText("1 job submitted")).toBeInTheDocument();
		});
		expect(submitJob).toHaveBeenCalledTimes(1);
	});

	it("keeps text typed while the batch ran and clears only what was submitted", async () => {
		renderBatchPanel([
			{ name: "alpha", port_type: "Str" },
			{ name: "beta", port_type: "Str" },
		]);
		let finish!: (value: CreateJobResponse) => void;
		vi.mocked(submitJobWithParams).mockReturnValueOnce(
			new Promise((resolve) => {
				finish = resolve;
			}),
		);
		fireEvent.change(screen.getByLabelText("alpha values (one per line)"), {
			target: { value: "a1" },
		});
		fireEvent.change(screen.getByLabelText("beta values (one per line)"), {
			target: { value: "b1" },
		});
		fireEvent.click(screen.getByRole("button", { name: "Submit Batch" }));
		await waitFor(() => expect(submitJobWithParams).toHaveBeenCalledTimes(1));

		fireEvent.change(screen.getByLabelText("beta values (one per line)"), {
			target: { value: "b-next" },
		});
		await act(async () => {
			finish(makeJobResponse("job-1"));
		});

		expect(await screen.findByText("1 job submitted")).toBeInTheDocument();
		expect(screen.getByLabelText("alpha values (one per line)")).toHaveValue("");
		expect(screen.getByLabelText("beta values (one per line)")).toHaveValue("b-next");
	});

	it("does not put an earlier batch's result or reset into the reopened panel", async () => {
		renderBatchPanel([{ name: "alpha", port_type: "Str" }]);
		let finish!: (value: CreateJobResponse) => void;
		vi.mocked(submitJobWithParams).mockReturnValueOnce(
			new Promise((resolve) => {
				finish = resolve;
			}),
		);
		fireEvent.change(screen.getByLabelText("alpha values (one per line)"), {
			target: { value: "a1" },
		});
		fireEvent.click(screen.getByRole("button", { name: "Submit Batch" }));
		await waitFor(() => expect(submitJobWithParams).toHaveBeenCalledTimes(1));

		act(() => {
			useUIStore.setState({ activeModal: null });
		});
		act(() => {
			useUIStore.setState({ activeModal: "batch" });
		});
		fireEvent.change(await screen.findByLabelText("alpha values (one per line)"), {
			target: { value: "typed after reopening" },
		});
		await act(async () => {
			finish(makeJobResponse("job-1"));
		});

		expect(screen.getByLabelText("alpha values (one per line)")).toHaveValue(
			"typed after reopening",
		);
		expect(screen.queryByText("1 job submitted")).not.toBeInTheDocument();
	});

	it("clears the last error when closed with the Close button", async () => {
		renderBatchPanel([
			{ name: "alpha", port_type: "Str" },
			{ name: "beta", port_type: "Str" },
		]);
		fireEvent.change(screen.getByLabelText("alpha values (one per line)"), {
			target: { value: "a1\na2" },
		});
		fireEvent.change(screen.getByLabelText("beta values (one per line)"), {
			target: { value: "b1" },
		});
		fireEvent.click(screen.getByRole("button", { name: "Submit Batch" }));
		await waitFor(() => {
			expect(
				screen.getByText(/1 row has mismatched line counts across ports\./),
			).toBeInTheDocument();
		});

		// The footer button, not the dialog's corner X (which already resets).
		const [footerClose] = screen
			.getAllByRole("button", { name: "Close" })
			.filter((button) => !button.className.includes("absolute"));
		fireEvent.click(footerClose);
		act(() => {
			useUIStore.setState({ activeModal: "batch" });
		});

		expect(
			await screen.findByLabelText("alpha values (one per line)"),
		).toBeInTheDocument();
		expect(
			screen.queryByText(/1 row has mismatched line counts across ports\./),
		).not.toBeInTheDocument();
	});

	it.each([
		{ portType: "Int" as const, badValue: "2.9" },
		{ portType: "Int" as const, badValue: "0,5" },
		{ portType: "Int" as const, badValue: "12px" },
		{ portType: "Int" as const, badValue: "1e3" },
		{ portType: "Int" as const, badValue: "0x10" },
		{ portType: "Int" as const, badValue: "9007199254740993" },
		{ portType: "Float" as const, badValue: "0,5" },
		{ portType: "Float" as const, badValue: "1.5px" },
		{ portType: "Float" as const, badValue: "Infinity" },
		{ portType: "Float" as const, badValue: "0x10" },
		{ portType: "Float" as const, badValue: "1.2.3" },
	])(
		"rejects non-strict $portType cell '$badValue' without submitting",
		async ({ portType, badValue }) => {
			renderBatchPanel([{ name: "amount", port_type: portType }]);

			fireEvent.change(screen.getByLabelText("amount values (one per line)"), {
				target: { value: badValue },
			});
			fireEvent.click(screen.getByRole("button", { name: "Submit Batch" }));

			await waitFor(() => {
				expect(
					screen.getByText(
						new RegExp(`amount row 1: invalid ${portType} value "${badValue}"`),
					),
				).toBeInTheDocument();
			});
			expect(submitJob).not.toHaveBeenCalled();
			expect(submitJobWithParams).not.toHaveBeenCalled();
		},
	);

	it("accepts strictly formatted signed integers and floats", async () => {
		renderBatchPanel([
			{ name: "offset", port_type: "Int" },
			{ name: "gain", port_type: "Float" },
		]);
		vi.mocked(submitJobWithParams)
			.mockResolvedValueOnce(makeJobResponse("job-1"))
			.mockResolvedValueOnce(makeJobResponse("job-2"))
			.mockResolvedValueOnce(makeJobResponse("job-3"));

		fireEvent.change(screen.getByLabelText("offset values (one per line)"), {
			target: { value: "-10\n+5\n0" },
		});
		fireEvent.change(screen.getByLabelText("gain values (one per line)"), {
			target: { value: "-2.5\n.25\n1e-2" },
		});
		fireEvent.click(screen.getByRole("button", { name: "Submit Batch" }));

		const workflow = useWorkflowStore.getState().exportWorkflow();
		await waitFor(() => {
			expect(submitJobWithParams).toHaveBeenCalledTimes(3);
		});
		expect(submitJobWithParams).toHaveBeenNthCalledWith(1, workflow, {
			offset: -10,
			gain: -2.5,
		});
		expect(submitJobWithParams).toHaveBeenNthCalledWith(2, workflow, {
			offset: 5,
			gain: 0.25,
		});
		expect(submitJobWithParams).toHaveBeenNthCalledWith(3, workflow, {
			offset: 0,
			gain: 0.01,
		});
	});

	it("treats null default_value as missing so blank cells are rejected instead of submitting 'null'", async () => {
		renderBatchPanel([
			{ name: "source", port_type: "Path", default_value: null },
			{ name: "label", port_type: "Str", default_value: null },
		]);

		fireEvent.change(screen.getByLabelText("source values (one per line)"), {
			target: { value: "/tmp/input.mkv" },
		});
		fireEvent.change(screen.getByLabelText("label values (one per line)"), {
			target: { value: " " },
		});

		fireEvent.click(screen.getByRole("button", { name: "Submit Batch" }));

		await waitFor(() => {
			expect(screen.getByText(/1 required value is missing\./)).toBeInTheDocument();
		});
		expect(
			screen.getByText(/label row 1: required value is blank/),
		).toBeInTheDocument();
		expect(submitJob).not.toHaveBeenCalled();
		expect(submitJobWithParams).not.toHaveBeenCalled();
	});
});
