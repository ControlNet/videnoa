import { type ReactNode, useEffect } from 'react'
import { selectIsDirty, useWorkflowStore } from '@/stores/workflow-store'
import { Header } from './Header'

interface AppShellProps {
  children: ReactNode
}

export function AppShell({ children }: AppShellProps) {
  const isDirty = useWorkflowStore(selectIsDirty)

  useEffect(() => {
    if (!isDirty) return
    // Keep protecting the unsaved canvas across routes (e.g. after Run navigates to Jobs).
    const confirmUnload = (event: BeforeUnloadEvent) => {
      event.preventDefault()
      event.returnValue = ''
    }
    window.addEventListener('beforeunload', confirmUnload)
    return () => {
      window.removeEventListener('beforeunload', confirmUnload)
    }
  }, [isDirty])

  return (
    <div className="flex flex-col h-full w-full overflow-hidden bg-background">
      <Header />
      <main className="flex-1 overflow-auto">
        {children}
      </main>
    </div>
  )
}
