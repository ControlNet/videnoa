import { act, fireEvent, render, screen } from "@testing-library/react";
import { MemoryRouter, Route, Routes, useNavigate } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useWorkflowStore } from "@/stores/workflow-store";
import { AppShell } from "../AppShell";

vi.mock("../Header", () => ({
	Header: () => null,
}));

function EditorRouteStub() {
	const navigate = useNavigate();
	return (
		<button
			type="button"
			onClick={() => {
				void navigate("/jobs");
			}}
		>
			Go to Jobs
		</button>
	);
}

function dispatchBeforeUnload(): Event {
	const event = new Event("beforeunload", { cancelable: true });
	window.dispatchEvent(event);
	return event;
}

function dirtyCanvas() {
	act(() => {
		useWorkflowStore.getState().addNode({
			id: "n1",
			type: "pipeline",
			position: { x: 0, y: 0 },
			data: { nodeType: "VideoInput", params: {} },
		});
	});
}

beforeEach(() => {
	useWorkflowStore.getState().clear();
});

describe("AppShell unsaved canvas guard", () => {
	it("keeps the beforeunload prompt active after navigating away from the editor", () => {
		const view = render(
			<MemoryRouter initialEntries={["/"]}>
				<AppShell>
					<Routes>
						<Route path="/" element={<EditorRouteStub />} />
						<Route path="/jobs" element={<div>Jobs route</div>} />
					</Routes>
				</AppShell>
			</MemoryRouter>,
		);

		expect(dispatchBeforeUnload().defaultPrevented).toBe(false);

		dirtyCanvas();
		expect(dispatchBeforeUnload().defaultPrevented).toBe(true);

		// Navigating to Jobs (e.g. after clicking Run) unmounts the editor route,
		// but the unsaved canvas is still held in memory and must stay protected.
		fireEvent.click(screen.getByRole("button", { name: "Go to Jobs" }));
		expect(screen.getByText("Jobs route")).toBeInTheDocument();
		expect(dispatchBeforeUnload().defaultPrevented).toBe(true);

		act(() => {
			useWorkflowStore.getState().markSaved();
		});
		expect(dispatchBeforeUnload().defaultPrevented).toBe(false);

		dirtyCanvas();
		expect(dispatchBeforeUnload().defaultPrevented).toBe(true);

		view.unmount();
		expect(dispatchBeforeUnload().defaultPrevented).toBe(false);
	});
});
