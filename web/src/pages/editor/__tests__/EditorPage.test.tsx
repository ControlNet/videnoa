import { act, fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { i18n } from "@/i18n";
import { useJobStore } from "@/stores/job-store";
import { useNodeDefinitions } from "@/stores/node-definitions-store";
import { useUIStore } from "@/stores/ui-store";
import { useWorkflowStore } from "@/stores/workflow-store";
import type { Job } from "@/types";
import { EditorPage } from "../EditorPage";

const reactFlowMock = vi.hoisted(() => {
	Object.defineProperty(window, "matchMedia", {
		writable: true,
		value: vi.fn().mockImplementation((query: string) => ({
			matches: query === "(prefers-color-scheme: dark)",
			media: query,
			onchange: null,
			addListener: vi.fn(),
			removeListener: vi.fn(),
			addEventListener: vi.fn(),
			removeEventListener: vi.fn(),
			dispatchEvent: vi.fn(),
		})),
	});

	return {
		props: {} as Record<string, unknown>,
		screenToFlowPosition: vi.fn(({ x, y }: { x: number; y: number }) => ({
			x,
			y,
		})),
		fitView: vi.fn(),
	};
});

const jobStoreMocks = vi.hoisted(() => ({
	fetchJobs: vi.fn().mockResolvedValue(undefined),
	subscribeToJob: vi.fn(),
	unsubscribeFromJob: vi.fn(),
}));

vi.mock("@xyflow/react", () => ({
	ReactFlow: (props: Record<string, unknown>) => {
		reactFlowMock.props = props;
		return (
			<div data-testid="react-flow">{props.children as React.ReactNode}</div>
		);
	},
	ReactFlowProvider: ({ children }: { children: React.ReactNode }) => (
		<>{children}</>
	),
	Background: () => null,
	MiniMap: () => null,
	Controls: () => null,
	BackgroundVariant: { Dots: "dots" },
	useReactFlow: () => ({
		screenToFlowPosition: reactFlowMock.screenToFlowPosition,
		fitView: reactFlowMock.fitView,
	}),
	applyNodeChanges: (_changes: unknown, nodes: unknown) => nodes,
	applyEdgeChanges: (_changes: unknown, edges: unknown) => edges,
}));

vi.mock("../NodePalette", () => ({
	NodePalette: () => null,
}));

vi.mock("../EditorToolbar", () => ({
	EditorToolbar: () => null,
}));

vi.mock("../PresetGallery", () => ({
	PresetGallery: () => null,
}));

vi.mock("../CustomNode", () => ({
	CustomNode: () => null,
	getPortType: vi.fn(
		(
			nodeType: string,
			handleId: string,
			direction: "input" | "output",
			nodeParams?: Record<string, string | number | boolean>,
		) => {
			if (
				nodeType === "TypeConversion" &&
				handleId === "value" &&
				direction === "output"
			) {
				const outputType = nodeParams?.output_type;
				return outputType === "Bool" ? "Bool" : "Str";
			}
			if (
				nodeType === "VideoOutput" &&
				handleId === "codec" &&
				direction === "input"
			) {
				return "Str";
			}
			if (
				nodeType === "VideoOutput" &&
				handleId === "crf" &&
				direction === "input"
			) {
				return "Int";
			}
			return "VideoFrames";
		},
	),
	getDefaultBackend: () => "cuda",
}));

vi.mock("../DeletableEdge", () => ({
	DeletableEdge: () => null,
}));

vi.mock("../TensorEdge", () => ({
	TensorEdge: () => null,
}));

vi.mock("../auto-layout", () => ({
	computeLayout: vi.fn(() => ({})),
}));

const VIDEO_INPUT_DESCRIPTOR = {
	node_type: "VideoInput",
	display_name: "Video Input",
	category: "input",
	accent_color: "#8B5CF6",
	icon: "file-video",
	inputs: [
		{
			name: "path",
			port_type: "Path",
			direction: "param",
			required: true,
			default_value: null,
			ui_hint: null,
			enum_options: null,
			dynamic_type_param: null,
		},
	],
	outputs: [
		{
			name: "frames",
			port_type: "VideoFrames",
			direction: "stream",
			required: true,
			default_value: null,
			ui_hint: null,
			enum_options: null,
			dynamic_type_param: null,
		},
	],
};

function makeJob(id: string, status: Job["status"]): Job {
	return {
		id,
		status,
		progress: null,
		created_at: "2026-02-14T00:00:00Z",
		started_at: null,
		completed_at: null,
		error: null,
	};
}

function getOnDropHandler() {
	const onDrop = reactFlowMock.props.onDrop;
	expect(onDrop).toBeTypeOf("function");
	return onDrop as (event: React.DragEvent) => void;
}

beforeEach(() => {
	vi.clearAllMocks();
	reactFlowMock.props = {};
	reactFlowMock.screenToFlowPosition.mockImplementation(
		({ x, y }: { x: number; y: number }) => ({ x, y }),
	);

	useWorkflowStore.setState({
		nodes: [],
		edges: [],
		past: [],
		future: [],
		currentFile: null,
		submittedJobId: null,
	});

	jobStoreMocks.fetchJobs.mockResolvedValue(undefined);
	useJobStore.setState({
		jobs: [],
		activeJobId: null,
		activeProgress: null,
		runtimePreviewsByNodeId: {},
		wsCleanup: null,
		fetchJobs: jobStoreMocks.fetchJobs,
		subscribeToJob: jobStoreMocks.subscribeToJob,
		unsubscribeFromJob: jobStoreMocks.unsubscribeFromJob,
	});

	useNodeDefinitions.setState({
		descriptors: [VIDEO_INPUT_DESCRIPTOR],
		loading: false,
		error: null,
		fetch: vi.fn().mockResolvedValue(undefined),
	});
});

describe("EditorPage drag-and-drop", () => {
	it("uses capped startup fit-view options for initial readability", () => {
		render(<EditorPage />);

		expect(reactFlowMock.props.fitView).toBe(true);
		expect(reactFlowMock.props.fitViewOptions).toMatchObject({
			padding: 0.28,
			minZoom: 0.35,
			maxZoom: 0.9,
		});
	});

	it("uses application/reactflow payload when available", () => {
		render(<EditorPage />);
		const onDrop = getOnDropHandler();

		const getData = vi.fn((mimeType: string) => {
			if (mimeType === "application/reactflow") return "VideoInput";
			return "UnknownFromFallback";
		});

		act(() => {
			onDrop({
				preventDefault: vi.fn(),
				clientX: 300,
				clientY: 180,
				dataTransfer: { getData } as unknown as DataTransfer,
			} as unknown as React.DragEvent);
		});

		expect(getData).toHaveBeenCalledWith("application/reactflow");
		expect(useWorkflowStore.getState().nodes).toHaveLength(1);
		expect(useWorkflowStore.getState().nodes[0].data.nodeType).toBe(
			"VideoInput",
		);
	});

	it("falls back to text/plain payload when custom MIME is empty", () => {
		render(<EditorPage />);
		const onDrop = getOnDropHandler();

		const getData = vi.fn((mimeType: string) => {
			if (mimeType === "application/reactflow") return "";
			if (mimeType === "text/plain") return "VideoInput";
			return "";
		});

		act(() => {
			onDrop({
				preventDefault: vi.fn(),
				clientX: 120,
				clientY: 44,
				dataTransfer: { getData } as unknown as DataTransfer,
			} as unknown as React.DragEvent);
		});

		expect(getData).toHaveBeenCalledWith("application/reactflow");
		expect(getData).toHaveBeenCalledWith("text/plain");
		expect(useWorkflowStore.getState().nodes).toHaveLength(1);
		expect(useWorkflowStore.getState().nodes[0].data.nodeType).toBe(
			"VideoInput",
		);
	});

	it("safely no-ops for invalid payload values", () => {
		render(<EditorPage />);
		const onDrop = getOnDropHandler();

		const getData = vi.fn((mimeType: string) => {
			if (mimeType === "application/reactflow") return "";
			if (mimeType === "text/plain") return "UnknownNodeType";
			return "";
		});

		act(() => {
			onDrop({
				preventDefault: vi.fn(),
				clientX: 90,
				clientY: 30,
				dataTransfer: { getData } as unknown as DataTransfer,
			} as unknown as React.DragEvent);
		});

		expect(useWorkflowStore.getState().nodes).toHaveLength(0);
	});

	it("enforces dynamic output type in isValidConnection", () => {
		const makeNodes = (
			outputType: "Str" | "Bool",
		): Array<{
			id: string;
			type: string;
			position: { x: number; y: number };
			data: {
				nodeType: string;
				params: Record<string, string | number | boolean>;
			};
		}> => [
			{
				id: "conv",
				type: "pipeline",
				position: { x: 0, y: 0 },
				data: {
					nodeType: "TypeConversion",
					params: { input_type: "Str", output_type: outputType },
				},
			},
			{
				id: "out",
				type: "pipeline",
				position: { x: 120, y: 0 },
				data: { nodeType: "VideoOutput", params: { codec: "libx265" } },
			},
		];

		useWorkflowStore.setState({
			nodes: makeNodes("Str"),
			edges: [],
		});

		const firstRender = render(<EditorPage />);
		const firstIsValidConnection = reactFlowMock.props.isValidConnection as
			| ((connection: {
					source: string;
					sourceHandle: string;
					target: string;
					targetHandle: string;
			  }) => boolean)
			| undefined;
		expect(firstIsValidConnection).toBeTypeOf("function");

		const validWhenStr = firstIsValidConnection?.({
			source: "conv",
			sourceHandle: "value",
			target: "out",
			targetHandle: "codec",
		});
		expect(validWhenStr).toBe(true);
		firstRender.unmount();

		useWorkflowStore.setState({
			nodes: makeNodes("Bool"),
			edges: [],
		});

		render(<EditorPage />);
		const secondIsValidConnection = reactFlowMock.props.isValidConnection as
			| ((connection: {
					source: string;
					sourceHandle: string;
					target: string;
					targetHandle: string;
			  }) => boolean)
			| undefined;
		expect(secondIsValidConnection).toBeTypeOf("function");

		const invalidWhenBool = secondIsValidConnection?.({
			source: "conv",
			sourceHandle: "value",
			target: "out",
			targetHandle: "codec",
		});

		expect(invalidWhenBool).toBe(false);
	});

	it("subscribes to the job submitted from this canvas and cleans up on unmount", () => {
		useJobStore.setState({ jobs: [makeJob("job-1", "running")] });
		useWorkflowStore.setState({ submittedJobId: "job-1" });

		const view = render(<EditorPage />);

		expect(jobStoreMocks.fetchJobs).toHaveBeenCalledTimes(1);
		expect(jobStoreMocks.subscribeToJob).toHaveBeenCalledWith("job-1");

		view.unmount();
		expect(jobStoreMocks.unsubscribeFromJob).toHaveBeenCalled();
	});

	it("does not track a running job that was not submitted from this canvas", () => {
		useJobStore.setState({ jobs: [makeJob("job-elsewhere", "running")] });

		render(<EditorPage />);

		expect(jobStoreMocks.subscribeToJob).not.toHaveBeenCalled();
	});

	it("tracks the canvas job even while another job runs", () => {
		useJobStore.setState({
			jobs: [makeJob("job-elsewhere", "running"), makeJob("job-1", "queued")],
		});
		useWorkflowStore.setState({ submittedJobId: "job-1" });

		render(<EditorPage />);

		expect(jobStoreMocks.subscribeToJob).toHaveBeenCalledTimes(1);
		expect(jobStoreMocks.subscribeToJob).toHaveBeenCalledWith("job-1");
	});

	it("stops tracking the canvas job once it has finished", () => {
		useJobStore.setState({
			jobs: [makeJob("job-1", "completed")],
			activeJobId: "job-1",
		});
		useWorkflowStore.setState({ submittedJobId: "job-1" });

		render(<EditorPage />);

		expect(jobStoreMocks.subscribeToJob).not.toHaveBeenCalled();
		expect(jobStoreMocks.unsubscribeFromJob).toHaveBeenCalled();
	});

	it("unsubscribes when no tracked job exists but active job id is set", () => {
		useJobStore.setState({ activeJobId: "job-stale" });

		render(<EditorPage />);

		expect(jobStoreMocks.unsubscribeFromJob).toHaveBeenCalled();
	});
});

describe("EditorPage deletion", () => {
	it("undoes a node and its connections deleted together in one step", () => {
		const first = { id: "n1", type: "pipeline", position: { x: 0, y: 0 }, data: { nodeType: "VideoInput", params: {} } };
		const second = { id: "n2", type: "pipeline", position: { x: 0, y: 0 }, data: { nodeType: "VideoInput", params: {} } };
		const edge = { id: "e1", source: "n1", target: "n2", sourceHandle: "frames", targetHandle: "frames" };
		useWorkflowStore.setState({ nodes: [first, second], edges: [edge] });
		render(<EditorPage />);
		const props = reactFlowMock.props as {
			onEdgesChange: (changes: unknown[]) => void;
			onNodesChange: (changes: unknown[]) => void;
			onDelete: (deleted: { nodes: unknown[]; edges: unknown[] }) => void;
		};

		// React Flow's Delete key: incident edges first, then the node, then onDelete.
		act(() => {
			props.onEdgesChange([{ type: "remove", id: "e1" }]);
			props.onNodesChange([{ type: "remove", id: "n1" }]);
			props.onDelete({ nodes: [first], edges: [edge] });
		});

		expect(useWorkflowStore.getState().nodes.map((node) => node.id)).toEqual(["n2"]);
		expect(useWorkflowStore.getState().edges).toEqual([]);
		expect(useWorkflowStore.getState().past).toHaveLength(1);

		act(() => {
			useWorkflowStore.getState().undo();
		});

		expect(useWorkflowStore.getState().nodes.map((node) => node.id)).toEqual(["n1", "n2"]);
		expect(useWorkflowStore.getState().edges.map((e) => e.id)).toEqual(["e1"]);
	});
});

describe("EditorPage Escape shortcut", () => {
	it("closes the open modal on Escape", () => {
		useUIStore.setState({ activeModal: "presets" });
		render(<EditorPage />);

		fireEvent.keyDown(document.body, { key: "Escape" });

		expect(useUIStore.getState().activeModal).toBeNull();
	});

	it("leaves the modal open when a nested dialog already handled Escape", () => {
		useUIStore.setState({ activeModal: "presets" });
		render(<EditorPage />);
		// Radix dismisses its top-most layer from a document capture listener
		// and marks the event handled with preventDefault().
		const dismissNestedDialog = (event: KeyboardEvent) => {
			event.preventDefault();
		};
		document.addEventListener("keydown", dismissNestedDialog, { capture: true, once: true });

		fireEvent.keyDown(document.body, { key: "Escape" });

		expect(useUIStore.getState().activeModal).toBe("presets");
	});
});

describe("EditorPage node definitions", () => {
	it("shows a failed /api/nodes load and retries it", () => {
		const fetchDefinitions = vi.fn().mockResolvedValue(undefined);
		useNodeDefinitions.setState({
			descriptors: [],
			error: "HTTP 500",
			fetch: fetchDefinitions,
		});
		render(<EditorPage />);

		expect(screen.getByRole("alert")).toHaveTextContent(
			"Could not load node definitions: HTTP 500",
		);
		fetchDefinitions.mockClear();
		fireEvent.click(screen.getByRole("button", { name: "Retry" }));
		expect(fetchDefinitions).toHaveBeenCalledWith({ force: true });
	});

	it("reloads node definitions when the window regains focus", () => {
		const fetchDefinitions = vi.fn().mockResolvedValue(undefined);
		useNodeDefinitions.setState({ fetch: fetchDefinitions });
		render(<EditorPage />);
		fetchDefinitions.mockClear();

		act(() => {
			window.dispatchEvent(new Event("focus"));
		});

		expect(fetchDefinitions).toHaveBeenCalledWith({ force: true });
	});
});

describe("EditorPage unsaved changes", () => {
	function unload(): Event {
		const event = new Event("beforeunload", { cancelable: true });
		window.dispatchEvent(event);
		return event;
	}

	it("asks the browser to confirm closing the page only while there are unsaved changes", () => {
		useWorkflowStore.getState().clear();
		render(<EditorPage />);
		expect(unload().defaultPrevented).toBe(false);

		act(() => {
			useWorkflowStore.getState().addNode({
				id: "n1",
				type: "pipeline",
				position: { x: 0, y: 0 },
				data: { nodeType: "VideoInput", params: {} },
			});
		});
		expect(unload().defaultPrevented).toBe(true);

		act(() => {
			useWorkflowStore.getState().markSaved();
		});
		expect(unload().defaultPrevented).toBe(false);
	});
});

describe("EditorPage empty canvas", () => {
	it("shows the empty-canvas hints in the selected language", async () => {
		await i18n.changeLanguage("zh-CN");
		render(<EditorPage />);

		expect(screen.getByText("从侧边栏拖入节点以构建管线")).toBeInTheDocument();
		expect(screen.getByText("或加载一个预设开始")).toBeInTheDocument();
		expect(screen.getByRole("button", { name: "加载预设" })).toBeInTheDocument();
	});
});

describe("EditorPage polling and keyboard shortcuts", () => {
	it("handles rejected background fetchJobs polls without unhandled rejections", async () => {
		const unhandled: unknown[] = [];
		const onUnhandled = (event: PromiseRejectionEvent) => {
			unhandled.push(event.reason);
		};
		window.addEventListener("unhandledrejection", onUnhandled);
		jobStoreMocks.fetchJobs.mockRejectedValue(new Error("worker offline"));
		try {
			render(<EditorPage />);
			await new Promise((resolve) => setTimeout(resolve, 20));
			expect(jobStoreMocks.fetchJobs).toHaveBeenCalled();
			expect(unhandled).toEqual([]);
		} finally {
			window.removeEventListener("unhandledrejection", onUnhandled);
		}
	});

	it("ignores Ctrl+Z inside editable fields and supports Shift+Ctrl+z redo", () => {
		render(<EditorPage />);
		act(() => {
			useWorkflowStore.getState().addNode({
				id: "n1",
				type: "pipeline",
				position: { x: 0, y: 0 },
				data: { nodeType: "VideoInput", params: {} },
			});
		});
		expect(useWorkflowStore.getState().nodes).toHaveLength(1);

		const input = document.createElement("input");
		document.body.appendChild(input);
		try {
			fireEvent.keyDown(input, { key: "z", ctrlKey: true });
			expect(useWorkflowStore.getState().nodes).toHaveLength(1);

			fireEvent.keyDown(document.body, { key: "z", ctrlKey: true });
			expect(useWorkflowStore.getState().nodes).toHaveLength(0);

			// Shift+Ctrl+z with lowercase `z` (e.g. CapsLock on) must still redo.
			fireEvent.keyDown(document.body, {
				key: "z",
				ctrlKey: true,
				shiftKey: true,
			});
			expect(useWorkflowStore.getState().nodes).toHaveLength(1);
		} finally {
			input.remove();
		}
	});
});
