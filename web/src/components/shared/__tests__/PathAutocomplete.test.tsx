import {
	act,
	fireEvent,
	render,
	screen,
	waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { FsEntry } from "@/api/client";
import { i18n, initializeI18n } from "@/i18n";
import { PathAutocomplete } from "../PathAutocomplete";

vi.mock("@/api/client", () => ({
	browseDirectory: vi.fn(),
}));

import { browseDirectory } from "@/api/client";

const MOCK_ENTRIES: FsEntry[] = [
	{ name: "Documents", is_dir: true, path: "/home/Documents" },
	{ name: "photo.jpg", is_dir: false, path: "/home/photo.jpg" },
];

beforeEach(async () => {
	initializeI18n();
	await i18n.changeLanguage("en");
	vi.mocked(browseDirectory).mockReset();
	vi.useFakeTimers({ shouldAdvanceTime: true });
});

afterEach(() => {
	vi.useRealTimers();
});

describe("PathAutocomplete", () => {
	it("renders input with placeholder", () => {
		render(<PathAutocomplete value="" onChange={vi.fn()} />);
		expect(screen.getByPlaceholderText("path/to/file")).toBeInTheDocument();
	});

	it("calls onChange when user types", () => {
		const onChange = vi.fn();
		render(<PathAutocomplete value="" onChange={onChange} />);
		const input = screen.getByPlaceholderText("path/to/file");
		fireEvent.change(input, { target: { value: "/home/" } });
		expect(onChange).toHaveBeenCalledWith("/home/");
	});

	it("shows suggestions from browseDirectory", async () => {
		vi.mocked(browseDirectory).mockResolvedValue(MOCK_ENTRIES);

		render(<PathAutocomplete value="/home/" onChange={vi.fn()} />);
		const input = screen.getByPlaceholderText("path/to/file");

		await act(async () => {
			fireEvent.focus(input);
			await vi.advanceTimersByTimeAsync(300);
		});

		await waitFor(() => {
			expect(screen.getByText("Documents")).toBeInTheDocument();
		});
	});

	it("drops the previous directory's entries as soon as the input changes", async () => {
		vi.mocked(browseDirectory)
			.mockResolvedValueOnce(MOCK_ENTRIES)
			.mockReturnValueOnce(new Promise<FsEntry[]>(() => {}));
		const onChange = vi.fn();
		render(<PathAutocomplete value="/home/" onChange={onChange} />);
		const input = screen.getByPlaceholderText("path/to/file");

		await act(async () => {
			fireEvent.focus(input);
			await vi.advanceTimersByTimeAsync(300);
		});
		expect(await screen.findByText("photo.jpg")).toBeInTheDocument();

		// Within the debounce, and then while the new lookup is in flight.
		fireEvent.change(input, { target: { value: "/srv/" } });
		expect(screen.queryByText("photo.jpg")).not.toBeInTheDocument();
		await act(async () => {
			await vi.advanceTimersByTimeAsync(300);
		});
		expect(screen.queryByText("photo.jpg")).not.toBeInTheDocument();
		expect(onChange).toHaveBeenLastCalledWith("/srv/");
	});

	it("shows folder and file icons", async () => {
		vi.mocked(browseDirectory).mockResolvedValue(MOCK_ENTRIES);

		render(<PathAutocomplete value="/home/" onChange={vi.fn()} />);
		const input = screen.getByPlaceholderText("path/to/file");

		await act(async () => {
			fireEvent.focus(input);
			await vi.advanceTimersByTimeAsync(300);
		});

		await waitFor(() => {
			expect(screen.getByText("Documents")).toBeInTheDocument();
		});

		const buttons = screen.getAllByRole("button");
		const folderButton = buttons.find((b) => b.textContent === "Documents");
		const fileButton = buttons.find((b) => b.textContent === "photo.jpg");

		expect(folderButton).toBeDefined();
		expect(fileButton).toBeDefined();

		if (!folderButton || !fileButton) {
			throw new Error(
				"Expected folder and file suggestion buttons to be present",
			);
		}

		const folderSvg = folderButton.querySelector("svg");
		expect(folderSvg).toBeTruthy();

		if (!folderSvg) {
			throw new Error("Expected folder icon SVG to be present");
		}
		expect(folderSvg.classList.toString()).toContain("text-amber-500");

		const fileSvg = fileButton.querySelector("svg");
		expect(fileSvg).toBeTruthy();

		if (!fileSvg) {
			throw new Error("Expected file icon SVG to be present");
		}
		expect(fileSvg.classList.toString()).toContain("text-muted-foreground");
	});

	it("calls onChange with directory path on folder click", async () => {
		const onChange = vi.fn();
		vi.mocked(browseDirectory).mockResolvedValue(MOCK_ENTRIES);

		render(<PathAutocomplete value="/home/" onChange={onChange} />);
		const input = screen.getByPlaceholderText("path/to/file");

		await act(async () => {
			fireEvent.focus(input);
			await vi.advanceTimersByTimeAsync(300);
		});

		await waitFor(() => {
			expect(screen.getByText("Documents")).toBeInTheDocument();
		});

		onChange.mockClear();
		fireEvent.click(screen.getByText("Documents"));

		expect(onChange).toHaveBeenCalledWith("/home/Documents/");
	});

	it("appends a backslash when a Windows folder is selected", async () => {
		const onChange = vi.fn();
		vi.mocked(browseDirectory).mockResolvedValue([
			{ name: "test data", is_dir: true, path: "G:\\videnoa\\test data" },
		]);

		render(<PathAutocomplete value={"G:\\videnoa\\"} onChange={onChange} />);
		const input = screen.getByPlaceholderText("path/to/file");

		await act(async () => {
			fireEvent.focus(input);
			await vi.advanceTimersByTimeAsync(300);
		});
		await waitFor(() => {
			expect(screen.getByText("test data")).toBeInTheDocument();
		});

		onChange.mockClear();
		fireEvent.click(screen.getByText("test data"));

		expect(onChange).toHaveBeenCalledWith("G:\\videnoa\\test data\\");
		await act(async () => {
			await vi.advanceTimersByTimeAsync(300);
		});
		expect(browseDirectory).toHaveBeenLastCalledWith("G:\\videnoa\\test data\\", "");
	});

	it("filters Windows input by the name after the last backslash", async () => {
		vi.mocked(browseDirectory).mockResolvedValue([
			{ name: "test data", is_dir: true, path: "G:\\videnoa\\test data" },
			{ name: "models", is_dir: true, path: "G:\\videnoa\\models" },
		]);

		render(<PathAutocomplete value={"G:\\videnoa\\Te"} onChange={vi.fn()} />);
		const input = screen.getByPlaceholderText("path/to/file");

		await act(async () => {
			fireEvent.focus(input);
			await vi.advanceTimersByTimeAsync(300);
		});

		await waitFor(() => {
			expect(screen.getByText("test data")).toBeInTheDocument();
		});
		expect(browseDirectory).toHaveBeenCalledWith("G:\\videnoa\\", "te");
		expect(screen.queryByText("models")).not.toBeInTheDocument();
	});

	it("sends the typed filename prefix to browseDirectory before truncation", async () => {
		vi.mocked(browseDirectory).mockResolvedValue([
			{ name: "Episode_250.mkv", is_dir: false, path: "/media/Episode_250.mkv" },
		]);

		render(<PathAutocomplete value="/media/Ep" onChange={vi.fn()} />);
		const input = screen.getByPlaceholderText("path/to/file");

		await act(async () => {
			fireEvent.focus(input);
			await vi.advanceTimersByTimeAsync(300);
		});

		await waitFor(() => {
			expect(screen.getByText("Episode_250.mkv")).toBeInTheDocument();
		});
		expect(browseDirectory).toHaveBeenCalledWith("/media/", "ep");
	});

	it("shows localized empty text in zh-CN", async () => {
		await i18n.changeLanguage("zh-CN");
		vi.mocked(browseDirectory)
			.mockResolvedValueOnce(MOCK_ENTRIES)
			.mockResolvedValueOnce([]);

		render(<PathAutocomplete value="/home/" onChange={vi.fn()} />);
		const input = screen.getByPlaceholderText("path/to/file");

		await act(async () => {
			fireEvent.focus(input);
			await vi.advanceTimersByTimeAsync(300);
		});

		await waitFor(() => {
			expect(screen.getByText("Documents")).toBeInTheDocument();
		});

		await act(async () => {
			fireEvent.change(input, { target: { value: "/home/not-found" } });
			await vi.advanceTimersByTimeAsync(300);
		});

		await waitFor(() => {
			expect(screen.getByText("未找到条目")).toBeInTheDocument();
		});
	});

	// A failed listing (401, 500, network) used to read as "No entries found".
	it("tells the user when the directory cannot be listed", async () => {
		vi.mocked(browseDirectory).mockRejectedValue(new Error("HTTP 500"));

		render(<PathAutocomplete value="/home/" onChange={vi.fn()} />);
		const input = screen.getByPlaceholderText("path/to/file");

		await act(async () => {
			fireEvent.focus(input);
			await vi.advanceTimersByTimeAsync(300);
		});

		await waitFor(() => {
			expect(screen.getByRole("alert")).toHaveTextContent(
				"Could not list this folder",
			);
		});
		expect(screen.queryByText("No entries found")).not.toBeInTheDocument();
	});

	it("stays closed after Escape while a lookup is still pending", async () => {
		vi.mocked(browseDirectory).mockResolvedValue(MOCK_ENTRIES);
		render(<PathAutocomplete value="/home/" onChange={vi.fn()} />);
		const input = screen.getByPlaceholderText("path/to/file");

		// The user types, then dismisses the popup before the debounce fires.
		fireEvent.change(input, { target: { value: "/home/D" } });
		fireEvent.keyDown(input, { key: "Escape" });
		await act(async () => {
			await vi.advanceTimersByTimeAsync(300);
		});

		expect(screen.queryByText("Documents")).not.toBeInTheDocument();
	});

	it("offers only the current lookup's entries and stays closed after a pick", async () => {
		let finishLookup: (entries: FsEntry[]) => void = () => {};
		vi.mocked(browseDirectory)
			.mockResolvedValueOnce(MOCK_ENTRIES)
			.mockReturnValueOnce(
				new Promise((resolve) => {
					finishLookup = resolve;
				}),
			);
		const onChange = vi.fn();
		render(<PathAutocomplete value="/home/" onChange={onChange} />);
		const input = screen.getByPlaceholderText("path/to/file");
		await act(async () => {
			fireEvent.focus(input);
			await vi.advanceTimersByTimeAsync(300);
		});
		await waitFor(() => {
			expect(screen.getByText("photo.jpg")).toBeInTheDocument();
		});

		// A second lookup starts: the earlier entries cannot be picked while
		// it runs, only the ones it answers with.
		fireEvent.change(input, { target: { value: "/home/p" } });
		await act(async () => {
			await vi.advanceTimersByTimeAsync(300);
		});
		expect(screen.queryByText("photo.jpg")).not.toBeInTheDocument();
		await act(async () => {
			finishLookup(MOCK_ENTRIES);
			await Promise.resolve();
		});
		fireEvent.click(await screen.findByText("photo.jpg"));

		expect(onChange).toHaveBeenLastCalledWith("/home/photo.jpg");
		expect(screen.queryByText("photo.jpg")).not.toBeInTheDocument();
	});

	it("stays closed after blur within the 300 ms debounce", async () => {
		vi.mocked(browseDirectory).mockResolvedValue(MOCK_ENTRIES);
		render(<PathAutocomplete value="/home/" onChange={vi.fn()} />);
		const input = screen.getByPlaceholderText("path/to/file");

		fireEvent.focus(input);
		fireEvent.change(input, { target: { value: "/home/D" } });
		fireEvent.blur(input);

		await act(async () => {
			await vi.advanceTimersByTimeAsync(300);
		});

		expect(browseDirectory).not.toHaveBeenCalled();
		expect(screen.queryByText("Documents")).not.toBeInTheDocument();
	});

	it("stays closed after blur while a lookup is in flight", async () => {
		let finishLookup: (entries: FsEntry[]) => void = () => {};
		vi.mocked(browseDirectory).mockReturnValueOnce(
			new Promise((resolve) => {
				finishLookup = resolve;
			}),
		);
		render(<PathAutocomplete value="/home/" onChange={vi.fn()} />);
		const input = screen.getByPlaceholderText("path/to/file");

		fireEvent.focus(input);
		await act(async () => {
			await vi.advanceTimersByTimeAsync(300);
		});
		expect(browseDirectory).toHaveBeenCalledTimes(1);

		fireEvent.blur(input);
		await act(async () => {
			finishLookup(MOCK_ENTRIES);
			await Promise.resolve();
		});

		expect(screen.queryByText("Documents")).not.toBeInTheDocument();
	});
});
