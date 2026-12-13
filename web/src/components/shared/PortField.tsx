import { useState } from 'react'
import type { WorkflowPort } from '@/types'
import { Input } from '@/components/ui/input'
import { Checkbox } from '@/components/ui/checkbox'
import { PathAutocomplete } from './PathAutocomplete'
import type { ParamValue } from './port-field-utils'

function NumericPortInput({
  value,
  step,
  onChange,
}: {
  value: ParamValue
  step: number
  onChange: (value: ParamValue) => void
}) {
  const [draft, setDraft] = useState(() => String(value))
  const [syncedValue, setSyncedValue] = useState(value)
  const [pendingSelfCommit, setPendingSelfCommit] = useState<{
    active: boolean
    value: string
  }>({ active: false, value: '' })

  if (value !== syncedValue) {
    setSyncedValue(value)
    if (pendingSelfCommit.active && value === pendingSelfCommit.value) {
      setPendingSelfCommit({ active: false, value: '' })
    } else {
      setPendingSelfCommit({ active: false, value: '' })
      setDraft(String(value))
    }
  }

  return (
    <Input
      type="number"
      step={step}
      value={draft}
      onChange={(e) => {
        const raw = e.target.value
        setDraft(raw)
        if (raw !== value) {
          setPendingSelfCommit({ active: true, value: raw })
        } else {
          setPendingSelfCommit({ active: false, value: '' })
        }
        onChange(raw)
      }}
    />
  )
}

export function PortField({
  port,
  value,
  onChange,
}: {
  port: WorkflowPort
  value: ParamValue
  onChange: (value: ParamValue) => void
}) {
  if (port.port_type === 'Bool') {
    return (
      <div className="flex items-center justify-between gap-3">
        <span className="text-sm text-foreground">{port.name}</span>
        <Checkbox
          checked={Boolean(value)}
          onCheckedChange={(v) => { onChange(!!v) }}
        />
      </div>
    )
  }

  if (port.port_type === 'Int') {
    return (
      <div className="space-y-1">
        <span className="text-sm text-foreground">{port.name}</span>
        <NumericPortInput step={1} value={value} onChange={onChange} />
      </div>
    )
  }

  if (port.port_type === 'Float') {
    return (
      <div className="space-y-1">
        <span className="text-sm text-foreground">{port.name}</span>
        <NumericPortInput step={0.01} value={value} onChange={onChange} />
      </div>
    )
  }

  if (port.port_type === 'Path') {
    return (
      <div className="space-y-1">
        <span className="text-sm text-foreground">{port.name}</span>
        <PathAutocomplete
          value={String(value)}
          onChange={(v) => { onChange(v) }}
        />
      </div>
    )
  }

  return (
    <div className="space-y-1">
      <span className="text-sm text-foreground">{port.name}</span>
      <Input
        type="text"
        value={String(value)}
        onChange={(e) => { onChange(e.target.value) }}
        placeholder={port.name}
      />
    </div>
  )
}
