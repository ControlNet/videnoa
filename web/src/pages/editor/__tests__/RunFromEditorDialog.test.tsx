import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { WorkflowPort } from "@/types";
import { RunFromEditorDialog } from "../RunFromEditorDialog";

vi.mock("react-router", () => ({ useNavigate: () => vi.fn() }));

function ports(): WorkflowPort[] {
	return [{ name: "scale", port_type: "Int", default_value: 2 }];
}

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
});
