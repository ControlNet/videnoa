import { act, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Toaster, toast } from "../Toaster";

beforeEach(() => {
	vi.useFakeTimers();
});

afterEach(() => {
	vi.useRealTimers();
});

it("dismisses a toast on time even when newer toasts keep arriving", () => {
	render(<Toaster />);

	act(() => {
		toast.info("first");
	});
	act(() => {
		vi.advanceTimersByTime(3_000);
	});
	act(() => {
		toast.info("second");
	});
	act(() => {
		vi.advanceTimersByTime(1_500);
	});

	expect(screen.queryByText("first")).not.toBeInTheDocument();
	expect(screen.getByText("second")).toBeInTheDocument();
});
