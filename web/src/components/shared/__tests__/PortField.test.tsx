import { fireEvent, render, screen } from "@testing-library/react";
import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import type { WorkflowPort } from "@/types";
import { PortField } from "../PortField";
import { convertParam, InvalidParamError, type ParamValue } from "../port-field-utils";

function ControlledPortField({
	port,
	initialValue,
	onValueChange,
}: {
	port: WorkflowPort;
	initialValue: ParamValue;
	onValueChange?: (value: ParamValue) => void;
}) {
	const [value, setValue] = useState<ParamValue>(initialValue);
	return (
		<PortField
			port={port}
			value={value}
			onChange={(next) => {
				setValue(next);
				onValueChange?.(next);
			}}
		/>
	);
}

describe("PortField", () => {
	it("preserves incomplete and empty Float drafts without resetting DOM", () => {
		const onValueChange = vi.fn();
		render(
			<ControlledPortField
				port={{ name: "alpha", port_type: "Float", default_value: 1 }}
				initialValue={1}
				onValueChange={onValueChange}
			/>,
		);

		const input = screen.getByRole("spinbutton") as HTMLInputElement;
		expect(input.value).toBe("1");

		fireEvent.change(input, { target: { value: "" } });
		expect(input.value).toBe("");
		expect(onValueChange).toHaveBeenLastCalledWith("");

		fireEvent.change(input, { target: { value: "0.5" } });
		expect(input.value).toBe("0.5");
		expect(onValueChange).toHaveBeenLastCalledWith("0.5");

		fireEvent.change(input, { target: { value: "-2.5" } });
		expect(input.value).toBe("-2.5");
		expect(onValueChange).toHaveBeenLastCalledWith("-2.5");

		fireEvent.change(input, { target: { value: ".5" } });
		expect(input.value).toBe(".5");
		expect(onValueChange).toHaveBeenLastCalledWith(".5");

		fireEvent.change(input, { target: { value: "1.0" } });
		expect(input.value).toBe("1.0");
		expect(onValueChange).toHaveBeenLastCalledWith("1.0");

		fireEvent.change(input, { target: { value: "1.05" } });
		expect(input.value).toBe("1.05");
		expect(onValueChange).toHaveBeenLastCalledWith("1.05");
	});

	it("preserves empty Int draft and passes raw string without clamping back to previous number", () => {
		const onChange = vi.fn();
		render(
			<PortField
				port={{ name: "scale", port_type: "Int", default_value: 2 }}
				value={4}
				onChange={onChange}
			/>,
		);

		const input = screen.getByRole("spinbutton") as HTMLInputElement;
		expect(input.value).toBe("4");

		fireEvent.change(input, { target: { value: "" } });
		expect(input.value).toBe("");
		expect(onChange).toHaveBeenLastCalledWith("");

		fireEvent.change(input, { target: { value: "007" } });
		expect(input.value).toBe("007");
		expect(onChange).toHaveBeenLastCalledWith("007");
	});

	it("resyncs draft when external value changes", () => {
		const onChange = vi.fn();
		const port: WorkflowPort = { name: "scale", port_type: "Int", default_value: 2 };
		const { rerender } = render(
			<PortField port={port} value={4} onChange={onChange} />,
		);

		const input = screen.getByRole("spinbutton") as HTMLInputElement;
		fireEvent.change(input, { target: { value: "" } });
		expect(input.value).toBe("");

		rerender(<PortField port={port} value={2} onChange={onChange} />);
		expect(input.value).toBe("2");
	});
});

describe("convertParam", () => {
	const intPort: WorkflowPort = { name: "scale", port_type: "Int" };
	const floatPort: WorkflowPort = { name: "alpha", port_type: "Float" };

	it("parses strict Int values and rejects invalid or empty ones", () => {
		expect(convertParam(intPort, 4)).toBe(4);
		expect(convertParam(intPort, " -10 ")).toBe(-10);
		expect(convertParam(intPort, "+5")).toBe(5);
		expect(convertParam(intPort, "-0")).toBe(0);

		expect(() => convertParam(intPort, "")).toThrow();
		expect(() => convertParam(intPort, "  ")).toThrow();
		expect(() => convertParam(intPort, "-")).toThrow();
		expect(() => convertParam(intPort, "1.5")).toThrow();
		expect(() => convertParam(intPort, "12px")).toThrow();
		expect(() => convertParam(intPort, "1e3")).toThrow();
		expect(() => convertParam(intPort, "9007199254740993")).toThrow();
		expect(() => convertParam(intPort, 1.5)).toThrow();
	});

	it("parses strict Float values and rejects invalid or empty ones", () => {
		expect(convertParam(floatPort, 1.05)).toBe(1.05);
		expect(convertParam(floatPort, " -2.5 ")).toBe(-2.5);
		expect(convertParam(floatPort, ".5")).toBe(0.5);
		expect(convertParam(floatPort, "1e-2")).toBe(0.01);
		expect(convertParam(floatPort, "-0")).toBe(0);

		expect(() => convertParam(floatPort, "")).toThrow();
		expect(() => convertParam(floatPort, "  ")).toThrow();
		expect(() => convertParam(floatPort, "-")).toThrow();
		expect(() => convertParam(floatPort, "1e")).toThrow();
		expect(() => convertParam(floatPort, "1.5px")).toThrow();
		expect(() => convertParam(floatPort, "Infinity")).toThrow();
		expect(() => convertParam(floatPort, Number.POSITIVE_INFINITY)).toThrow();
		expect(() => convertParam(floatPort, Number.NaN)).toThrow();
	});

	it("uses the port default for a blank Int or Float field", () => {
		expect(convertParam({ name: "scale", port_type: "Int", default_value: 2 }, "")).toBe(2);
		expect(convertParam({ name: "scale", port_type: "Int", default_value: 2 }, "  ")).toBe(2);
		expect(convertParam({ name: "alpha", port_type: "Float", default_value: 0.5 }, "")).toBe(0.5);
	});

	it("names the port and type when a value is invalid", () => {
		expect(() => convertParam(intPort, "")).toThrow(
			expect.objectContaining({ portName: "scale", portType: "Int" }),
		);
		expect(() => convertParam(floatPort, "x")).toThrow(InvalidParamError);
	});

	it("converts Bool and Str/Path values", () => {
		expect(convertParam({ name: "flag", port_type: "Bool" }, true)).toBe(true);
		expect(convertParam({ name: "flag", port_type: "Bool" }, false)).toBe(false);
		expect(convertParam({ name: "label", port_type: "Str" }, 123)).toBe("123");
		expect(convertParam({ name: "input", port_type: "Path" }, "/a/b.mkv")).toBe("/a/b.mkv");
	});
});
