import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { getAbout, healthCheck, listJobs } from '@/api/client'
import { i18n, initializeI18n } from '@/i18n'
import { LOCALE_STORAGE_KEY, SUPPORTED_LOCALES } from '@/i18n/locales/types'
import { Header } from '../Header'

vi.mock('@/api/client', () => ({
  getAbout: vi.fn(),
  healthCheck: vi.fn(),
  listJobs: vi.fn(),
}))

const originalTauri = (globalThis as { __TAURI__?: unknown }).__TAURI__

beforeEach(async () => {
  vi.clearAllMocks()
  initializeI18n()
  await i18n.changeLanguage('en')
  window.localStorage.removeItem(LOCALE_STORAGE_KEY)
  vi.mocked(getAbout).mockResolvedValue({
    name: 'Videnoa',
    version: '9.9.9-test',
    source_url: 'https://github.com/ControlNet/videnoa',
  })
  vi.mocked(healthCheck).mockResolvedValue({ status: 'ok' })
  vi.mocked(listJobs).mockResolvedValue([])
  delete (globalThis as { __TAURI__?: unknown }).__TAURI__
})

afterEach(() => {
  if (originalTauri === undefined) {
    delete (globalThis as { __TAURI__?: unknown }).__TAURI__
    return
  }

  ;(globalThis as { __TAURI__?: unknown }).__TAURI__ = originalTauri
})

describe('Header desktop runtime gating', () => {
  it('renders safely in browser runtime', async () => {
    render(
			<MemoryRouter>
				<Header />
			</MemoryRouter>,
		)

		const projectLink = screen.getByRole('link', { name: 'Videnoa' })
		expect(projectLink).toHaveAttribute(
			'href',
			'https://github.com/ControlNet/videnoa',
		)
		expect(projectLink).toHaveAttribute('target', '_blank')
		expect(projectLink).toHaveAttribute('rel', 'noopener noreferrer')
		// The version identifies the server, so it is read from it, not from the bundle.
		expect(await screen.findByText('v9.9.9-test')).toBeInTheDocument()

		expect(screen.getByRole('banner')).toHaveAttribute('data-desktop-runtime', 'false')
		expect(await screen.findByText('Editor')).toBeInTheDocument()
		expect(screen.queryByRole('button', { name: 'Minimize window' })).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Toggle maximize window' })).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Close window' })).not.toBeInTheDocument()
  })

  it('shows desktop controls and dispatches window actions when Tauri window API is present', async () => {
    const minimize = vi.fn()
    const toggleMaximize = vi.fn()
    const close = vi.fn()

    ;(globalThis as { __TAURI__?: unknown }).__TAURI__ = {
      window: {
        getCurrentWindow: () => ({
          minimize,
          toggleMaximize,
          close,
        }),
      },
    }

    render(
      <MemoryRouter>
        <Header />
      </MemoryRouter>,
    )

    expect(await screen.findByText('Editor')).toBeInTheDocument()
    expect(screen.getByRole('banner')).toHaveAttribute('data-desktop-runtime', 'true')

    fireEvent.click(screen.getByRole('button', { name: 'Minimize window' }))
    fireEvent.click(screen.getByRole('button', { name: 'Toggle maximize window' }))
    fireEvent.click(screen.getByRole('button', { name: 'Close window' }))

    expect(minimize).toHaveBeenCalledTimes(1)
    expect(toggleMaximize).toHaveBeenCalledTimes(1)
    expect(close).toHaveBeenCalledTimes(1)
  })

  it('switches locale and persists locale state', async () => {
    render(
      <MemoryRouter>
        <Header />
      </MemoryRouter>,
    )

    const localeMenuTrigger = screen.getByRole('button', { name: 'Select language' })
    fireEvent.pointerDown(localeMenuTrigger, { button: 0, ctrlKey: false })

    const localeOptions = await screen.findAllByRole('menuitemradio')
    expect(localeOptions).toHaveLength(SUPPORTED_LOCALES.length)
    expect(
      screen.getByRole('menuitemradio', { name: 'English' }),
    ).toHaveAttribute('aria-checked', 'true')

    fireEvent.click(screen.getByRole('menuitemradio', { name: '简体中文' }))

    expect(await screen.findByText('编辑器')).toBeInTheDocument()
    await waitFor(() => {
      expect(window.localStorage.getItem(LOCALE_STORAGE_KEY)).toBe('zh-CN')
      expect(document.documentElement.lang).toBe('zh-CN')
    })
  })
})

describe('Header server status polling', () => {
  it('does not let an older, slower poll overwrite a newer status', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    try {
      let finishFirst!: (jobs: Awaited<ReturnType<typeof listJobs>>) => void
      vi.mocked(listJobs)
        .mockReturnValueOnce(new Promise((resolve) => { finishFirst = resolve }))
        .mockResolvedValue([
          { id: 'j1', status: 'running', created_at: '2025-01-01T00:00:00Z' } as Awaited<ReturnType<typeof listJobs>>[number],
        ])
      render(
        <MemoryRouter>
          <Header />
        </MemoryRouter>,
      )

      // The second poll starts while the first is still waiting, and answers busy.
      await vi.advanceTimersByTimeAsync(5000)
      expect(await screen.findByTitle('Server connected: workflow running')).toBeInTheDocument()

      finishFirst([])
      await vi.advanceTimersByTimeAsync(0)
      expect(screen.getByTitle('Server connected: workflow running')).toBeInTheDocument()
      expect(screen.queryByTitle('Server connected: idle')).not.toBeInTheDocument()
    } finally {
      vi.useRealTimers()
    }
  })
})
