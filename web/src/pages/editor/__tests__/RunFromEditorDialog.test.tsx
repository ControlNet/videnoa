import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { toast } from "@/components/shared/Toaster";
import { useJobStore } from "@/stores/job-store";
import { useWorkflowStore } from "@/stores/workflow-store";
import type { WorkflowPort } from "@/types";
import { RunFromEditorDialog } from "../RunFromEditorDialog";

vi.mock("react-router", () => ({ useNavigate: () => vi.fn() }));
vi.mock("@/components/shared/Toaster", () => ({
	toast: { success: vi.fn(), error: vi.fn(), info: vi.fn() },
}));

function ports(): WorkflowPort[] {
	return [{ name: "scale", port_type: "Int", default_value: 2 }];
}

// The ports the canvas's WorkflowInput node declares.
const NODE_PORTS: WorkflowPort[] = [...ports(), { name: "alpha", port_type: "Float" }];

beforeEach(() => {
	vi.clearAllMocks();
	useWorkflowStore.setState({
		exportWorkflow: () => ({
			nodes: [{ id: "wi", node_type: "WorkflowInput", params: { ports: NODE_PORTS } }],
			connections: [],
		}),
	});
});

describe("RunFromEditorDialog", () => {
	it("starts from the defaults each time it opens", () => {
		const onOpenChange = vi.fn();
		const { rerender } = render(
			<RunFromEditorDialog open onOpenChange={onOpenChange} inputs={ports()} />,
		);
		fireEvent.change(screen.getByRole("spinbutton"), { target: { value: "4" } });
		expect(screen.getByRole("spinbutton")).toHaveValue(4);

		// Cancel, then Run again with a workflow that has the same port.
		rerender(
			<RunFromEditorDialog open={false} onOpenChange={onOpenChange} inputs={ports()} />,
		);
		rerender(<RunFromEditorDialog open onOpenChange={onOpenChange} inputs={ports()} />);

		expect(screen.getByRole("spinbutton")).toHaveValue(2);
	});

	it("submits the port default when a numeric field is left blank", async () => {
		const submitJob = vi.fn().mockResolvedValue("job-1");
		useJobStore.setState({ submitJob });
		render(<RunFromEditorDialog open onOpenChange={vi.fn()} inputs={ports()} />);

		fireEvent.change(screen.getByRole("spinbutton"), { target: { value: "" } });
		fireEvent.click(screen.getByRole("button", { name: "Run" }));

		await waitFor(() => {
			expect(submitJob).toHaveBeenCalledTimes(1);
		});
		expect(submitJob.mock.calls[0][0].nodes[0].params).toEqual({ ports: NODE_PORTS, scale: 2 });
		expect(toast.error).not.toHaveBeenCalled();
	});

	it("explains a blank numeric field without a default", async () => {
		const submitJob = vi.fn().mockResolvedValue("job-1");
		useJobStore.setState({ submitJob });
		render(
			<RunFromEditorDialog
				open
				onOpenChange={vi.fn()}
				inputs={[{ name: "alpha", port_type: "Float" }]}
			/>,
		);

		fireEvent.change(screen.getByRole("spinbutton"), { target: { value: "" } });
		fireEvent.click(screen.getByRole("button", { name: "Run" }));

		await waitFor(() => {
			expect(toast.error).toHaveBeenCalledWith("Enter a number for \u201calpha\u201d");
		});
		expect(submitJob).not.toHaveBeenCalled();
	});
});
