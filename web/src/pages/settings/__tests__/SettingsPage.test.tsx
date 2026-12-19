import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError, getConfig, updateConfig } from "@/api/client";
import { i18n, initializeI18n } from "@/i18n";
import type { AppConfig } from "@/types";
import { SettingsPage } from "../SettingsPage";

vi.mock("@/api/client", async (importOriginal) => ({
	...(await importOriginal<typeof import("@/api/client")>()),
	getConfig: vi.fn(),
	updateConfig: vi.fn(),
}));

vi.mock("@/components/shared/Toaster", () => ({
	toast: { success: vi.fn(), error: vi.fn(), info: vi.fn() },
}));

function makeConfig(overrides: Partial<AppConfig> = {}): AppConfig {
	return {
		paths: {
			models_dir: "models",
			trt_cache_dir: "trt_cache",
			presets_dir: "presets",
			workflows_dir: "data/workflows",
		},
		server: {
			port: 3000,
			host: "0.0.0.0",
		},
		locale: "en",
		performance: {
			profiling_enabled: false,
		},
		...overrides,
	};
}

beforeEach(async () => {
	vi.clearAllMocks();
	initializeI18n();
	await i18n.changeLanguage("en");
});

describe("SettingsPage profiling toggle", () => {
	it("renders profiling toggle and saves profiling_enabled changes", async () => {
		vi.mocked(getConfig).mockResolvedValue({ config: makeConfig(), etag: '"v1"' });
		vi.mocked(updateConfig).mockResolvedValue({
			config: makeConfig({ performance: { profiling_enabled: true } }),
			etag: '"v2"',
		});

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);

		await waitFor(() => {
			expect(getConfig).toHaveBeenCalledTimes(1);
		});

		const profilingToggle = screen.getByLabelText("Profiling telemetry");
		expect(profilingToggle).not.toBeChecked();

		fireEvent.click(profilingToggle);
		expect(profilingToggle).toBeChecked();

		const saveButton = screen.getByRole("button", { name: "Save" });
		expect(saveButton).not.toBeDisabled();
		fireEvent.click(saveButton);

		await waitFor(() => {
			expect(updateConfig).toHaveBeenCalledTimes(1);
		});

		expect(updateConfig).toHaveBeenCalledWith(
			expect.objectContaining({
				performance: { profiling_enabled: true },
			}),
			'"v1"',
		);
	});

	it("keeps iroh relays when the iroh toggle changes", async () => {
		const iroh = { enabled: true, relay_urls: ["https://relay.example.test"] };
		vi.mocked(getConfig).mockResolvedValue({ config: makeConfig({ iroh }), etag: '"v1"' });
		vi.mocked(updateConfig).mockResolvedValue({ config: makeConfig({ iroh: { ...iroh, enabled: false } }), etag: '"v2"' });

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);
		await waitFor(() => {
			expect(getConfig).toHaveBeenCalledTimes(1);
		});

		fireEvent.click(screen.getByLabelText("Enable iroh"));
		fireEvent.click(screen.getByRole("button", { name: "Save" }));

		await waitFor(() => {
			expect(updateConfig).toHaveBeenCalledTimes(1);
		});
		expect(updateConfig).toHaveBeenCalledWith(
			expect.objectContaining({
				iroh: { enabled: false, relay_urls: ["https://relay.example.test"] },
			}),
			'"v1"',
		);
	});

	it("edits iroh relays one per line, opts into public relays, and drops both when cleared", async () => {
		const iroh = { enabled: true, relay_urls: ["https://relay.example.test"] };
		vi.mocked(getConfig).mockResolvedValue({ config: makeConfig({ iroh }), etag: '"v1"' });
		vi.mocked(updateConfig).mockImplementation(async (config) => ({ config, etag: '"v2"' }));

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);
		const relays = await screen.findByLabelText(/^Relay URLs/);
		expect(relays).toHaveValue("https://relay.example.test");

		// Blank lines and surrounding spaces are not part of the saved list.
		fireEvent.change(relays, {
			target: { value: " https://relay.example.test\n\nhttp://10.0.0.5:3340 \n" },
		});
		expect(relays).toHaveValue(" https://relay.example.test\n\nhttp://10.0.0.5:3340 \n");
		const usePublic = screen.getByLabelText(/Also use the public iroh relays/);
		expect(usePublic).not.toBeChecked();
		fireEvent.click(usePublic);
		fireEvent.click(screen.getByRole("button", { name: "Save" }));
		await waitFor(() => {
			expect(updateConfig).toHaveBeenCalledTimes(1);
		});
		expect(vi.mocked(updateConfig).mock.calls[0]?.[0].iroh).toEqual({
			enabled: true,
			relay_urls: ["https://relay.example.test", "http://10.0.0.5:3340"],
			use_public_relays: true,
		});
		await waitFor(() => {
			expect(relays).toHaveValue("https://relay.example.test\nhttp://10.0.0.5:3340");
		});

		// An empty list returns to the public relays, as omitted keys.
		fireEvent.change(relays, { target: { value: "" } });
		expect(usePublic).toBeDisabled();
		fireEvent.click(screen.getByRole("button", { name: "Save" }));
		await waitFor(() => {
			expect(updateConfig).toHaveBeenCalledTimes(2);
		});
		expect(vi.mocked(updateConfig).mock.calls[1]?.[0].iroh).toEqual({ enabled: true });
	});

	it("normalizes legacy config responses that omit performance section", async () => {
		const legacyConfig = {
			paths: {
				models_dir: "models",
				trt_cache_dir: "trt_cache",
				presets_dir: "presets",
				workflows_dir: "data/workflows",
			},
			server: {
				port: 3000,
				host: "0.0.0.0",
			},
			locale: "en",
		} as unknown as AppConfig;

		vi.mocked(getConfig).mockResolvedValue({ config: legacyConfig, etag: '"v1"' });
		vi.mocked(updateConfig).mockResolvedValue({ config: makeConfig(), etag: '"v2"' });

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);

		await waitFor(() => {
			expect(screen.getByLabelText("Profiling telemetry")).toBeInTheDocument();
		});

		expect(screen.getByLabelText("Profiling telemetry")).not.toBeChecked();
		expect(screen.queryByText("Something went wrong")).not.toBeInTheDocument();
	});

	// Settings are one document: a save based on an old version (e.g. after
	// the desktop language switch wrote it) must not revert the newer one.
	it("reloads and says so when the settings changed elsewhere", async () => {
		vi.mocked(getConfig)
			.mockResolvedValueOnce({ config: makeConfig(), etag: '"v1"' })
			.mockResolvedValueOnce({
				config: makeConfig({ locale: "zh-CN", performance: { profiling_enabled: true } }),
				etag: '"v2"',
			});
		vi.mocked(updateConfig).mockRejectedValue(
			new ApiError(412, "changed", { error: "changed", code: "config_changed" }),
		);

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);
		const models = await screen.findByLabelText(/^Models/);
		fireEvent.change(models, { target: { value: "other-models" } });
		fireEvent.click(screen.getByRole("button", { name: "Save" }));

		await waitFor(() => {
			expect(getConfig).toHaveBeenCalledTimes(2);
		});
		expect(updateConfig).toHaveBeenCalledWith(
			expect.objectContaining({
				paths: expect.objectContaining({ models_dir: "other-models" }),
			}),
			'"v1"',
		);
		expect(
			await screen.findByText(
				"Settings were changed elsewhere and have been reloaded. Apply your changes again.",
			),
		).toBeInTheDocument();
		expect(screen.getByLabelText(/^Models/)).toHaveValue("models");
		expect(screen.getByLabelText("Profiling telemetry")).toBeChecked();
	});
});

describe("SettingsPage save in flight", () => {
	it("locks the fields until the save answers, so no edit is lost", async () => {
		vi.mocked(getConfig).mockResolvedValueOnce({ config: makeConfig(), etag: '"v1"' });
		let finishSave!: (value: Awaited<ReturnType<typeof updateConfig>>) => void;
		vi.mocked(updateConfig).mockReturnValueOnce(
			new Promise((resolve) => {
				finishSave = resolve;
			}),
		);
		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);
		const models = await screen.findByLabelText(/^Models/);
		fireEvent.change(models, { target: { value: "other-models" } });
		fireEvent.click(screen.getByRole("button", { name: "Save" }));

		await waitFor(() => expect(updateConfig).toHaveBeenCalledTimes(1));
		expect(screen.getByLabelText(/^Models/)).toBeDisabled();
		expect(screen.getByLabelText("Profiling telemetry")).toBeDisabled();

		await act(async () => {
			finishSave({
				config: makeConfig({
					paths: { ...makeConfig().paths, models_dir: "other-models" },
				}),
				etag: '"v2"',
			});
		});
		expect(screen.getByLabelText(/^Models/)).toBeEnabled();
		expect(screen.getByLabelText(/^Models/)).toHaveValue("other-models");
	});

	it("reports a failed reload after a conflict instead of saying it reloaded", async () => {
		vi.mocked(getConfig)
			.mockResolvedValueOnce({ config: makeConfig(), etag: '"v1"' })
			.mockRejectedValueOnce(new Error("reload failed: worker unreachable"));
		vi.mocked(updateConfig).mockRejectedValue(
			new ApiError(412, "changed", { error: "changed", code: "config_changed" }),
		);
		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);
		fireEvent.change(await screen.findByLabelText(/^Models/), {
			target: { value: "other-models" },
		});
		fireEvent.click(screen.getByRole("button", { name: "Save" }));

		expect(
			await screen.findByText("reload failed: worker unreachable"),
		).toBeInTheDocument();
		expect(
			screen.queryByText(
				"Settings were changed elsewhere and have been reloaded. Apply your changes again.",
			),
		).not.toBeInTheDocument();
	});
});

describe("SettingsPage server section", () => {
	afterEach(() => {
		delete (globalThis as { __TAURI__?: unknown }).__TAURI__;
	});

	function renderPage() {
		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);
	}

	it("shows the configured host and port in the browser", async () => {
		vi.mocked(getConfig).mockResolvedValue({ config: makeConfig(), etag: '"v1"' });

		renderPage();

		const server = await screen.findByRole("region", { name: "Server" });
		await waitFor(() => {
			expect(within(server).getByText("3000")).toBeInTheDocument();
		});
		expect(within(server).getByText("0.0.0.0")).toBeInTheDocument();
	});

	// The desktop app binds 127.0.0.1 on a port chosen at start and ignores
	// server.host/server.port, so showing them would be misleading.
	it("marks host and port as not applicable in the desktop app and keeps them on save", async () => {
		(globalThis as { __TAURI__?: unknown }).__TAURI__ = { window: { appWindow: {} } };
		vi.mocked(getConfig).mockResolvedValue({ config: makeConfig(), etag: '"v1"' });
		vi.mocked(updateConfig).mockImplementation(async (config) => ({ config, etag: '"v2"' }));

		renderPage();

		const models = await screen.findByLabelText(/^Models/);
		const server = screen.getByRole("region", { name: "Server" });
		expect(within(server).getByText(/Not used by the desktop app/)).toBeInTheDocument();
		expect(within(server).queryByText("3000")).not.toBeInTheDocument();
		expect(within(server).queryByText("0.0.0.0")).not.toBeInTheDocument();

		fireEvent.change(models, { target: { value: "other-models" } });
		fireEvent.click(screen.getByRole("button", { name: "Save" }));
		await waitFor(() => {
			expect(updateConfig).toHaveBeenCalledTimes(1);
		});
		expect(updateConfig).toHaveBeenCalledWith(
			expect.objectContaining({ server: { port: 3000, host: "0.0.0.0" } }),
			'"v1"',
		);
	});
});

describe("SettingsPage loading", () => {
	it("shows the load error with a retry instead of spinning forever", async () => {
		vi.mocked(getConfig)
			.mockRejectedValueOnce(new Error("config unavailable"))
			.mockResolvedValueOnce({ config: makeConfig(), etag: '"v1"' });

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);

		expect(await screen.findByRole("alert")).toHaveTextContent("config unavailable");
		fireEvent.click(screen.getByRole("button", { name: "Retry" }));

		expect(await screen.findByLabelText("Profiling telemetry")).toBeInTheDocument();
		expect(getConfig).toHaveBeenCalledTimes(2);
	});

	it("keeps unsaved edits when the language changes", async () => {
		vi.mocked(getConfig).mockResolvedValue({ config: makeConfig(), etag: '"v1"' });

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);
		const profilingToggle = await screen.findByLabelText("Profiling telemetry");
		fireEvent.click(profilingToggle);

		await act(async () => {
			await i18n.changeLanguage("zh-CN");
		});

		expect(getConfig).toHaveBeenCalledTimes(1);
		expect(document.getElementById("performance-profiling-enabled")).toBeChecked();
	});

	it("keeps unsaved edits when videnoa-password-changed fires without config changes", async () => {
		vi.mocked(getConfig).mockResolvedValue({ config: makeConfig(), etag: '"v1"' });
		vi.mocked(updateConfig).mockImplementation(async (config) => ({ config, etag: '"v2"' }));

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);

		const models = await screen.findByLabelText(/^Models/);
		const profiling = screen.getByLabelText("Profiling telemetry");
		fireEvent.change(models, { target: { value: "custom-models" } });
		fireEvent.click(profiling);

		await act(async () => {
			window.dispatchEvent(new Event("videnoa-password-changed"));
		});
		await waitFor(() => {
			expect(getConfig).toHaveBeenCalledTimes(2);
		});

		expect(models).toHaveValue("custom-models");
		expect(profiling).toBeChecked();
		expect(screen.getByRole("button", { name: "Save" })).toBeEnabled();

		fireEvent.click(screen.getByRole("button", { name: "Save" }));
		await waitFor(() => {
			expect(updateConfig).toHaveBeenCalledTimes(1);
		});
		expect(updateConfig).toHaveBeenCalledWith(
			expect.objectContaining({
				paths: expect.objectContaining({ models_dir: "custom-models" }),
				performance: { profiling_enabled: true },
			}),
			'"v1"',
		);
	});

	it("keeps unsaved edits while syncing iroh.enabled=false after password removal", async () => {
		const irohOn = { enabled: true, relay_urls: ["https://relay.example.test"] };
		const irohOff = { enabled: false, relay_urls: ["https://relay.example.test"] };
		vi.mocked(getConfig)
			.mockResolvedValueOnce({ config: makeConfig({ iroh: irohOn }), etag: '"v1"' })
			.mockResolvedValueOnce({ config: makeConfig({ iroh: irohOff }), etag: '"v2"' });
		vi.mocked(updateConfig).mockImplementation(async (config) => ({ config, etag: '"v3"' }));

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);

		const models = await screen.findByLabelText(/^Models/);
		fireEvent.change(models, { target: { value: "custom-models" } });
		expect(screen.getByLabelText("Enable iroh")).toBeChecked();

		await act(async () => {
			window.dispatchEvent(new Event("videnoa-password-changed"));
		});
		await waitFor(() => {
			expect(getConfig).toHaveBeenCalledTimes(2);
		});

		expect(models).toHaveValue("custom-models");
		expect(screen.getByLabelText("Enable iroh")).not.toBeChecked();

		fireEvent.click(screen.getByRole("button", { name: "Save" }));
		await waitFor(() => {
			expect(updateConfig).toHaveBeenCalledTimes(1);
		});
		expect(updateConfig).toHaveBeenCalledWith(
			expect.objectContaining({
				paths: expect.objectContaining({ models_dir: "custom-models" }),
				iroh: irohOff,
			}),
			'"v2"',
		);
	});

	it("reloads a clean form when videnoa-password-changed turns iroh off", async () => {
		vi.mocked(getConfig)
			.mockResolvedValueOnce({ config: makeConfig({ iroh: { enabled: true } }), etag: '"v1"' })
			.mockResolvedValueOnce({ config: makeConfig({ iroh: { enabled: false } }), etag: '"v2"' });

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);

		expect(await screen.findByLabelText("Enable iroh")).toBeChecked();

		await act(async () => {
			window.dispatchEvent(new Event("videnoa-password-changed"));
		});
		await waitFor(() => {
			expect(screen.getByLabelText("Enable iroh")).not.toBeChecked();
		});
		expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
	});

	it("keeps unsaved edits and original ETag when unrelated settings changed before videnoa-password-changed", async () => {
		vi.mocked(getConfig)
			.mockResolvedValueOnce({ config: makeConfig({ locale: "en" }), etag: '"v1"' })
			.mockResolvedValueOnce({ config: makeConfig({ locale: "zh-CN" }), etag: '"v2"' });
		vi.mocked(updateConfig).mockImplementation(async (config) => ({ config, etag: '"v3"' }));

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);

		const models = await screen.findByLabelText(/^Models/);
		fireEvent.change(models, { target: { value: "custom-models" } });

		await act(async () => {
			window.dispatchEvent(new Event("videnoa-password-changed"));
		});
		await waitFor(() => {
			expect(getConfig).toHaveBeenCalledTimes(2);
		});

		expect(models).toHaveValue("custom-models");
		fireEvent.click(screen.getByRole("button", { name: "Save" }));
		await waitFor(() => {
			expect(updateConfig).toHaveBeenCalledTimes(1);
		});
		expect(updateConfig).toHaveBeenCalledWith(
			expect.objectContaining({
				paths: expect.objectContaining({ models_dir: "custom-models" }),
			}),
			'"v1"',
		);
	});
});

describe("SettingsPage secure_cookie guard", () => {
	afterEach(() => {
		vi.unstubAllGlobals();
	});

	it("refuses enabling secure_cookie over plain HTTP", async () => {
		vi.stubGlobal("location", { ...window.location, protocol: "http:" });
		vi.mocked(getConfig).mockResolvedValue({
			config: makeConfig({
				auth: {
					session_absolute_seconds: 2592000,
					session_idle_seconds: 604800,
					secure_cookie: false,
				},
			}),
			etag: '"v1"',
		});

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);

		const secureCookie = await screen.findByLabelText("Require HTTPS for session cookies");
		expect(secureCookie).not.toBeChecked();

		fireEvent.click(secureCookie);
		expect(secureCookie).toBeChecked();
		fireEvent.click(screen.getByRole("button", { name: "Save" }));

		expect(
			await screen.findByText(
				"Cannot enable HTTPS-only session cookies over plain HTTP. Open this service over HTTPS first.",
			),
		).toBeInTheDocument();
		expect(updateConfig).not.toHaveBeenCalled();
	});

	it("allows keeping or disabling secure_cookie over plain HTTP when already enabled", async () => {
		vi.stubGlobal("location", { ...window.location, protocol: "http:" });
		vi.mocked(getConfig).mockResolvedValue({
			config: makeConfig({
				auth: {
					session_absolute_seconds: 2592000,
					session_idle_seconds: 604800,
					secure_cookie: true,
				},
			}),
			etag: '"v1"',
		});
		vi.mocked(updateConfig).mockImplementation(async (config) => ({ config, etag: '"v2"' }));

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);

		const profilingToggle = await screen.findByLabelText("Profiling telemetry");
		fireEvent.click(profilingToggle);
		fireEvent.click(screen.getByRole("button", { name: "Save" }));

		await waitFor(() => {
			expect(updateConfig).toHaveBeenCalledTimes(1);
		});
		expect(updateConfig).toHaveBeenCalledWith(
			expect.objectContaining({
				auth: expect.objectContaining({ secure_cookie: true }),
			}),
			'"v1"',
		);

		fireEvent.click(screen.getByLabelText("Require HTTPS for session cookies"));
		fireEvent.click(screen.getByRole("button", { name: "Save" }));

		await waitFor(() => {
			expect(updateConfig).toHaveBeenCalledTimes(2);
		});
		expect(updateConfig).toHaveBeenLastCalledWith(
			expect.objectContaining({
				auth: expect.objectContaining({ secure_cookie: false }),
			}),
			'"v2"',
		);
	});

	it("allows enabling secure_cookie when served over HTTPS", async () => {
		vi.stubGlobal("location", { ...window.location, protocol: "https:" });
		vi.mocked(getConfig).mockResolvedValue({
			config: makeConfig({
				auth: {
					session_absolute_seconds: 2592000,
					session_idle_seconds: 604800,
					secure_cookie: false,
				},
			}),
			etag: '"v1"',
		});
		vi.mocked(updateConfig).mockImplementation(async (config) => ({ config, etag: '"v2"' }));

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);

		const secureCookie = await screen.findByLabelText("Require HTTPS for session cookies");
		fireEvent.click(secureCookie);
		fireEvent.click(screen.getByRole("button", { name: "Save" }));

		await waitFor(() => {
			expect(updateConfig).toHaveBeenCalledTimes(1);
		});
		expect(updateConfig).toHaveBeenCalledWith(
			expect.objectContaining({
				auth: expect.objectContaining({ secure_cookie: true }),
			}),
			'"v1"',
		);
	});
});

describe("SettingsPage request ordering", () => {
	it("ignores a stale password-changed reload that resolves after Save", async () => {
		let resolveSlowReload: (value: { config: AppConfig; etag: string | null }) => void = () => {};
		vi.mocked(getConfig)
			.mockResolvedValueOnce({
				config: makeConfig({ paths: { models_dir: "models-v1", trt_cache_dir: "trt_cache", presets_dir: "presets", workflows_dir: "data/workflows" } }),
				etag: '"v1"',
			})
			.mockReturnValueOnce(
				new Promise((resolve) => {
					resolveSlowReload = resolve;
				}),
			);
		vi.mocked(updateConfig).mockResolvedValue({
			config: makeConfig({
				paths: { models_dir: "models-v2", trt_cache_dir: "trt_cache", presets_dir: "presets", workflows_dir: "data/workflows" },
				performance: { profiling_enabled: true },
			}),
			etag: '"v2"',
		});

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);

		const models = await screen.findByLabelText(/^Models/);
		expect(models).toHaveValue("models-v1");

		// Edit and trigger a slow videnoa-password-changed reload before saving.
		fireEvent.change(models, { target: { value: "models-v2" } });
		fireEvent.click(screen.getByLabelText("Profiling telemetry"));
		act(() => {
			window.dispatchEvent(new Event("videnoa-password-changed"));
		});
		await waitFor(() => {
			expect(getConfig).toHaveBeenCalledTimes(2);
		});

		// Save finishes cleanly with v2 first.
		fireEvent.click(screen.getByRole("button", { name: "Save" }));
		await waitFor(() => {
			expect(updateConfig).toHaveBeenCalledTimes(1);
		});
		expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();

		// The slow v1 reload now resolves; it must not revert the saved v2 state.
		await act(async () => {
			resolveSlowReload({
				config: makeConfig({
					paths: { models_dir: "models-v1", trt_cache_dir: "trt_cache", presets_dir: "presets", workflows_dir: "data/workflows" },
					iroh: { enabled: false },
				}),
				etag: '"v1"',
			});
			await Promise.resolve();
		});

		expect(screen.getByLabelText(/^Models/)).toHaveValue("models-v2");
		expect(screen.getByLabelText("Profiling telemetry")).toBeChecked();
	});

	it("ignores a stale reloadConfig response when a newer reload starts", async () => {
		let resolveSlowReset: (value: { config: AppConfig; etag: string | null }) => void = () => {};
		vi.mocked(getConfig)
			.mockResolvedValueOnce({
				config: makeConfig({ paths: { models_dir: "initial", trt_cache_dir: "trt_cache", presets_dir: "presets", workflows_dir: "data/workflows" } }),
				etag: '"v1"',
			})
			.mockReturnValueOnce(
				new Promise((resolve) => {
					resolveSlowReset = resolve;
				}),
			)
			.mockResolvedValueOnce({
				config: makeConfig({ paths: { models_dir: "latest", trt_cache_dir: "trt_cache", presets_dir: "presets", workflows_dir: "data/workflows" } }),
				etag: '"v3"',
			});

		render(
			<MemoryRouter>
				<SettingsPage />
			</MemoryRouter>,
		);

		expect(await screen.findByLabelText(/^Models/)).toHaveValue("initial");

		// Trigger Reset (slow reloadConfig), then a newer password-changed reload resolves first.
		fireEvent.click(screen.getByRole("button", { name: "Reset" }));
		await waitFor(() => {
			expect(getConfig).toHaveBeenCalledTimes(2);
		});

		await act(async () => {
			window.dispatchEvent(new Event("videnoa-password-changed"));
		});
		await waitFor(() => {
			expect(getConfig).toHaveBeenCalledTimes(3);
		});
		await waitFor(() => {
			expect(screen.getByLabelText(/^Models/)).toHaveValue("latest");
		});

		// Stale Reset response resolves afterwards and must not overwrite "latest".
		await act(async () => {
			resolveSlowReset({
				config: makeConfig({ paths: { models_dir: "stale-reset", trt_cache_dir: "trt_cache", presets_dir: "presets", workflows_dir: "data/workflows" } }),
				etag: '"v2"',
			});
			await Promise.resolve();
		});

		expect(screen.getByLabelText(/^Models/)).toHaveValue("latest");
	});
});
