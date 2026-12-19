import { beforeEach, describe, expect, it, vi } from "vitest";

vi.hoisted(() => {
	Object.defineProperty(window, "matchMedia", {
		writable: true,
		value: vi.fn().mockImplementation((query: string) => ({
			matches: false,
			media: query,
			onchange: null,
			addListener: vi.fn(),
			removeListener: vi.fn(),
			addEventListener: vi.fn(),
			removeEventListener: vi.fn(),
			dispatchEvent: vi.fn(),
		})),
	});
});

import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { ApiError, saveWorkflow } from "@/api/client";
import { toast } from "@/components/shared/Toaster";
import { TooltipProvider } from "@/components/ui/tooltip";
import { selectIsDirty, useWorkflowStore } from "@/stores/workflow-store";
import { EditorToolbar } from "../EditorToolbar";

vi.mock("@/api/client", async (importOriginal) => ({
	...(await importOriginal<typeof import("@/api/client")>()),
	saveWorkflow: vi.fn(),
}));

vi.mock("@/components/shared/Toaster", () => ({
	toast: { success: vi.fn(), error: vi.fn(), info: vi.fn() },
}));

vi.mock("react-router", () => ({ useNavigate: () => vi.fn() }));

const WORKFLOW = {
	nodes: [{ id: "p1", node_type: "Print", params: { value: "x" } }],
	connections: [],
};

function savedEntry(filename: string, name: string) {
	return {
		filename,
		name,
		description: "",
		workflow: WORKFLOW,
		has_interface: false,
	};
}

function renderToolbar() {
	return render(
		<TooltipProvider>
			<EditorToolbar onAutoLayout={vi.fn()} onFitView={vi.fn()} />
		</TooltipProvider>,
	);
}

async function saveAs(name: string) {
	fireEvent.click(screen.getByRole("button", { name: "Save" }));
	const input = await screen.findByPlaceholderText("Workflow name");
	fireEvent.change(input, { target: { value: name } });
	const popover = input.closest("[role='dialog']") as HTMLElement;
	fireEvent.click(within(popover).getByRole("button", { name: "Save" }));
}

beforeEach(() => {
	// Reset, not clear: a failed test must not leave queued answers behind.
	vi.resetAllMocks();
	useWorkflowStore.getState().loadWorkflow(WORKFLOW);
});

describe("EditorToolbar save", () => {
	it("saves a loaded workflow back to the file it came from", async () => {
		// A file copied on disk keeps the original's JSON name.
		useWorkflowStore.getState().setCurrentFile({
			filename: "copy.json",
			name: "Original",
			description: "d",
		});
		vi.mocked(saveWorkflow).mockResolvedValue(savedEntry("copy.json", "Original"));
		renderToolbar();

		fireEvent.click(screen.getByRole("button", { name: "Save" }));

		await waitFor(() => expect(saveWorkflow).toHaveBeenCalledTimes(1));
		expect(saveWorkflow).toHaveBeenCalledWith(
			"Original",
			"d",
			expect.objectContaining({ nodes: expect.any(Array) }),
			{ filename: "copy.json", overwrite: true },
		);
	});

	it("does not open Save as when saving a loaded workflow", async () => {
		useWorkflowStore.getState().setCurrentFile({
			filename: "loaded.json",
			name: "Loaded",
			description: "",
		});
		vi.mocked(saveWorkflow).mockResolvedValue(savedEntry("loaded.json", "Loaded"));
		renderToolbar();

		fireEvent.click(screen.getByRole("button", { name: "Save" }));

		await waitFor(() => expect(toast.success).toHaveBeenCalledTimes(1));
		expect(saveWorkflow).toHaveBeenCalledTimes(1);
		expect(screen.queryByPlaceholderText("Workflow name")).toBeNull();
	});

	it("asks before Save as replaces an existing workflow", async () => {
		vi.mocked(saveWorkflow)
			.mockRejectedValueOnce(
				new ApiError(409, "exists", { error: "exists", code: "workflow_exists" }),
			)
			.mockResolvedValueOnce(savedEntry("Dup.json", "Dup"));
		renderToolbar();

		await saveAs("Dup");

		const dialog = await screen.findByRole("dialog", { name: "Replace workflow?" });
		expect(saveWorkflow).toHaveBeenCalledTimes(1);
		expect(vi.mocked(saveWorkflow).mock.calls[0][3]).toBeUndefined();
		expect(useWorkflowStore.getState().currentFile).toBeNull();

		fireEvent.click(screen.getByRole("button", { name: "Replace" }));

		await waitFor(() => expect(saveWorkflow).toHaveBeenCalledTimes(2));
		expect(vi.mocked(saveWorkflow).mock.calls[1][3]).toEqual({ overwrite: true });
		await waitFor(() =>
			expect(useWorkflowStore.getState().currentFile?.filename).toBe("Dup.json"),
		);
		expect(dialog).not.toBeInTheDocument();
	});

	it("does not give a workflow loaded during Save as the saved file's name", async () => {
		let finishSave: (entry: ReturnType<typeof savedEntry>) => void = () => {};
		vi.mocked(saveWorkflow).mockReturnValueOnce(
			new Promise((resolve) => {
				finishSave = resolve;
			}),
		);
		renderToolbar();

		await saveAs("A");
		await waitFor(() => expect(saveWorkflow).toHaveBeenCalledTimes(1));

		// Workflow B finishes loading while A's save is still in flight.
		useWorkflowStore.getState().loadWorkflow({
			nodes: [{ id: "p2", node_type: "Print", params: { value: "y" } }],
			connections: [],
		});
		useWorkflowStore
			.getState()
			.setCurrentFile({ filename: "B.json", name: "B", description: "" });
		finishSave(savedEntry("A.json", "A"));

		await waitFor(() => expect(toast.success).toHaveBeenCalledTimes(1));
		expect(useWorkflowStore.getState().currentFile?.filename).toBe("B.json");
	});

	it("does not mark a workflow loaded during Save with the saved graph", async () => {
		useWorkflowStore
			.getState()
			.setCurrentFile({ filename: "A.json", name: "A", description: "" });
		let finishSave: (entry: ReturnType<typeof savedEntry>) => void = () => {};
		vi.mocked(saveWorkflow).mockReturnValueOnce(
			new Promise((resolve) => {
				finishSave = resolve;
			}),
		);
		renderToolbar();

		fireEvent.click(screen.getByRole("button", { name: "Save" }));
		await waitFor(() => expect(saveWorkflow).toHaveBeenCalledTimes(1));

		useWorkflowStore.getState().loadWorkflow({
			nodes: [{ id: "p2", node_type: "Print", params: { value: "y" } }],
			connections: [],
		});
		useWorkflowStore
			.getState()
			.setCurrentFile({ filename: "B.json", name: "B", description: "" });
		finishSave(savedEntry("A.json", "A"));

		await waitFor(() => expect(toast.success).toHaveBeenCalledTimes(1));
		expect(selectIsDirty(useWorkflowStore.getState())).toBe(false);
	});

	it("replaces the workflow the user confirmed, as it was when Save as started", async () => {
		let rejectFirst: (err: unknown) => void = () => {};
		vi.mocked(saveWorkflow)
			.mockReturnValueOnce(
				new Promise((_, reject) => {
					rejectFirst = reject;
				}),
			)
			.mockResolvedValueOnce(savedEntry("A.json", "A"));
		renderToolbar();

		await saveAs("A");
		await waitFor(() => expect(saveWorkflow).toHaveBeenCalledTimes(1));
		const firstWorkflow = vi.mocked(saveWorkflow).mock.calls[0][2];
		// The name cannot change, nor a second save start, while A is in flight.
		const nameInput = screen.getByPlaceholderText("Workflow name");
		expect(nameInput).toBeDisabled();
		const popover = nameInput.closest("[role='dialog']") as HTMLElement;
		fireEvent.click(within(popover).getByRole("button", { name: "Save" }));
		expect(saveWorkflow).toHaveBeenCalledTimes(1);

		rejectFirst(new ApiError(409, "exists", { error: "exists", code: "workflow_exists" }));
		await screen.findByRole("dialog", { name: "Replace workflow?" });

		// The canvas changes behind the confirmation.
		useWorkflowStore.getState().updateNodeParams("p1", { value: "edited" });

		fireEvent.click(screen.getByRole("button", { name: "Replace" }));

		await waitFor(() => expect(saveWorkflow).toHaveBeenCalledTimes(2));
		const [name, , workflow, options] = vi.mocked(saveWorkflow).mock.calls[1];
		expect(name).toBe("A");
		expect(workflow).toBe(firstWorkflow);
		expect(options).toEqual({ overwrite: true });
		await waitFor(() =>
			expect(useWorkflowStore.getState().currentFile?.filename).toBe("A.json"),
		);
		// The edit made after Save as started is still unsaved.
		expect(selectIsDirty(useWorkflowStore.getState())).toBe(true);
	});

	it("does not give a canvas cleared during Save as the saved file's name", async () => {
		useWorkflowStore.getState().clear();
		useWorkflowStore.getState().loadWorkflow(WORKFLOW);
		useWorkflowStore.getState().clear();
		useWorkflowStore.getState().addNode({
			id: "a1",
			type: "pipeline",
			position: { x: 0, y: 0 },
			data: { nodeType: "Print", params: { value: "a" } },
		});
		let finishSave: (entry: ReturnType<typeof savedEntry>) => void = () => {};
		vi.mocked(saveWorkflow).mockReturnValueOnce(
			new Promise((resolve) => {
				finishSave = resolve;
			}),
		);
		renderToolbar();

		await saveAs("A");
		await waitFor(() => expect(saveWorkflow).toHaveBeenCalledTimes(1));

		// Workflow B is started on a cleared canvas: it has the same (empty)
		// saved baseline as A had.
		useWorkflowStore.getState().clear();
		useWorkflowStore.getState().addNode({
			id: "b1",
			type: "pipeline",
			position: { x: 0, y: 0 },
			data: { nodeType: "Print", params: { value: "b" } },
		});
		finishSave(savedEntry("A.json", "A"));

		await waitFor(() => expect(toast.success).toHaveBeenCalledTimes(1));
		expect(useWorkflowStore.getState().currentFile).toBeNull();
		expect(selectIsDirty(useWorkflowStore.getState())).toBe(true);
	});

	it("does not ask to replace over a canvas loaded while Save as ran", async () => {
		let rejectSave: (err: unknown) => void = () => {};
		vi.mocked(saveWorkflow).mockReturnValueOnce(
			new Promise((_, reject) => {
				rejectSave = reject;
			}),
		);
		renderToolbar();

		await saveAs("A");
		await waitFor(() => expect(saveWorkflow).toHaveBeenCalledTimes(1));
		useWorkflowStore.getState().loadWorkflow({
			nodes: [{ id: "p2", node_type: "Print", params: { value: "y" } }],
			connections: [],
		});
		await act(async () => {
			rejectSave(new ApiError(409, "exists", { error: "exists", code: "workflow_exists" }));
		});

		expect(screen.queryByRole("dialog", { name: "Replace workflow?" })).toBeNull();
		expect(saveWorkflow).toHaveBeenCalledTimes(1);
	});

	it("explains that a preset's name cannot be used", async () => {
		vi.mocked(saveWorkflow).mockRejectedValueOnce(
			new ApiError(409, "preset", { error: "preset", code: "workflow_name_is_preset" }),
		);
		renderToolbar();

		await saveAs("interpolation-2x");

		await waitFor(() =>
			expect(toast.error).toHaveBeenCalledWith(
				"“interpolation-2x” is a preset's name. Save the workflow under another name.",
			),
		);
		expect(screen.queryByRole("dialog", { name: "Replace workflow?" })).toBeNull();
	});
});
