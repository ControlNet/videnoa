import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { TooltipProvider } from "@/components/ui/tooltip";
import { i18n, initializeI18n } from "@/i18n";
import { useJobStore } from "@/stores/job-store";
import { useWorkflowStore } from "@/stores/workflow-store";
import { EditorToolbar } from "../EditorToolbar";
import { RunFromEditorDialog } from "../RunFromEditorDialog";

const navigate = vi.hoisted(() => vi.fn());

vi.mock("react-router", () => ({
	useNavigate: () => navigate,
}));

vi.mock("@/api/client", () => ({
	saveWorkflow: vi.fn(),
}));

vi.mock("@/components/shared/Toaster", () => ({
	toast: { success: vi.fn(), error: vi.fn(), info: vi.fn() },
}));

beforeEach(async () => {
	initializeI18n();
	await i18n.changeLanguage("en");
	vi.clearAllMocks();
	useWorkflowStore.setState({
		nodes: [
			{
				id: "n1",
				type: "pipeline",
				position: { x: 0, y: 0 },
				data: { nodeType: "VideoInput", params: {} },
			},
		],
		edges: [],
		past: [],
		future: [],
		currentFile: null,
		submittedJobId: null,
	});
	useJobStore.setState({
		submitJob: vi.fn().mockResolvedValue("job-from-canvas"),
	});
});

describe("editor submit paths record the canvas job", () => {
	it("records the job started from the toolbar Run button", async () => {
		render(
			<TooltipProvider>
				<EditorToolbar onAutoLayout={vi.fn()} onFitView={vi.fn()} />
			</TooltipProvider>,
		);

		fireEvent.click(screen.getByRole("button", { name: "Run Workflow" }));

		await waitFor(() => {
			expect(navigate).toHaveBeenCalledWith("/jobs");
		});
		expect(useWorkflowStore.getState().submittedJobId).toBe("job-from-canvas");
	});

	it("records the job started from the run-parameters dialog", async () => {
		render(
			<RunFromEditorDialog open onOpenChange={vi.fn()} inputs={[]} />,
		);

		fireEvent.click(screen.getByRole("button", { name: "Run" }));

		await waitFor(() => {
			expect(navigate).toHaveBeenCalledWith("/jobs");
		});
		expect(useWorkflowStore.getState().submittedJobId).toBe("job-from-canvas");
	});

	it.each(["toolbar", "dialog"])(
		"does not give a workflow loaded during a %s submission the job",
		async (path) => {
			let resolveSubmit!: (jobId: string) => void;
			useJobStore.setState({
				submitJob: vi.fn().mockReturnValue(
					new Promise<string>((resolve) => {
						resolveSubmit = resolve;
					}),
				),
			});
			const onOpenChange = vi.fn();
			if (path === "toolbar") {
				render(
					<TooltipProvider>
						<EditorToolbar onAutoLayout={vi.fn()} onFitView={vi.fn()} />
					</TooltipProvider>,
				);
				fireEvent.click(screen.getByRole("button", { name: "Run Workflow" }));
			} else {
				render(<RunFromEditorDialog open onOpenChange={onOpenChange} inputs={[]} />);
				fireEvent.click(screen.getByRole("button", { name: "Run" }));
			}
			await waitFor(() => expect(useJobStore.getState().submitJob).toHaveBeenCalled());

			useWorkflowStore.getState().loadWorkflow({
				nodes: [{ id: "n1", node_type: "VideoInput", params: {} }],
				connections: [],
			});
			await act(async () => {
				resolveSubmit("job-from-a");
				await Promise.resolve();
			});

			expect(useWorkflowStore.getState().submittedJobId).toBeNull();
			expect(navigate).not.toHaveBeenCalled();
			expect(onOpenChange).not.toHaveBeenCalled();
		},
	);

	it("does not close or leave the reopened run dialog when an earlier submission answers", async () => {
		let resolveSubmit!: (jobId: string) => void;
		useJobStore.setState({
			submitJob: vi.fn().mockReturnValue(
				new Promise<string>((resolve) => {
					resolveSubmit = resolve;
				}),
			),
		});
		const onOpenChange = vi.fn();
		const view = render(<RunFromEditorDialog open onOpenChange={onOpenChange} inputs={[]} />);
		fireEvent.click(screen.getByRole("button", { name: "Run" }));
		await waitFor(() => expect(useJobStore.getState().submitJob).toHaveBeenCalled());

		// Escape, then Run again on the same workflow before the answer.
		view.rerender(<RunFromEditorDialog open={false} onOpenChange={onOpenChange} inputs={[]} />);
		view.rerender(<RunFromEditorDialog open onOpenChange={onOpenChange} inputs={[]} />);
		await act(async () => {
			resolveSubmit("job-earlier");
			await Promise.resolve();
		});

		// The job is still this canvas's; the reopened dialog stays.
		expect(useWorkflowStore.getState().submittedJobId).toBe("job-earlier");
		expect(onOpenChange).not.toHaveBeenCalled();
		expect(navigate).not.toHaveBeenCalled();
	});

	it("guards toolbar Run against double clicks while submission is in flight", async () => {
		let resolveSubmit!: (jobId: string) => void;
		const submitJob = vi.fn().mockReturnValue(
			new Promise<string>((resolve) => {
				resolveSubmit = resolve;
			}),
		);
		useJobStore.setState({ submitJob });

		render(
			<TooltipProvider>
				<EditorToolbar onAutoLayout={vi.fn()} onFitView={vi.fn()} />
			</TooltipProvider>,
		);

		const runButton = screen.getByRole("button", { name: "Run Workflow" });
		// Rapid double-click before React re-renders the disabled state.
		act(() => {
			runButton.click();
			runButton.click();
		});
		expect(runButton).toBeDisabled();
		fireEvent.click(runButton);
		expect(submitJob).toHaveBeenCalledTimes(1);

		await act(async () => {
			resolveSubmit("job-single");
			await Promise.resolve();
		});
		await waitFor(() => {
			expect(navigate).toHaveBeenCalledWith("/jobs");
		});
		expect(submitJob).toHaveBeenCalledTimes(1);
		expect(runButton).toBeEnabled();
	});

	it("re-enables toolbar Run after a failed submission so the user can retry", async () => {
		const submitJob = vi
			.fn()
			.mockRejectedValueOnce(new Error("worker busy"))
			.mockResolvedValueOnce("job-retry");
		useJobStore.setState({ submitJob });

		render(
			<TooltipProvider>
				<EditorToolbar onAutoLayout={vi.fn()} onFitView={vi.fn()} />
			</TooltipProvider>,
		);

		const runButton = screen.getByRole("button", { name: "Run Workflow" });
		fireEvent.click(runButton);
		await waitFor(() => {
			expect(runButton).toBeEnabled();
		});

		fireEvent.click(runButton);
		await waitFor(() => {
			expect(navigate).toHaveBeenCalledWith("/jobs");
		});
		expect(submitJob).toHaveBeenCalledTimes(2);
	});
});
