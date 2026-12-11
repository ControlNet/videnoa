import type { WorkflowPort } from '@/types'

export type ParamValue = string | number | boolean

export function getDefaultValue(port: WorkflowPort): ParamValue {
  if (port.default_value != null) {
    if (port.port_type === 'Bool') return Boolean(port.default_value)
    if (port.port_type === 'Int') return Number(port.default_value)
    if (port.port_type === 'Float') return Number(port.default_value)
    return String(port.default_value)
  }
  if (port.port_type === 'Bool') return false
  if (port.port_type === 'Int') return 0
  if (port.port_type === 'Float') return 0.0
  return ''
}

export function buildDefaults(
  inputs: WorkflowPort[],
): Record<string, ParamValue> {
  const values: Record<string, ParamValue> = {}
  for (const port of inputs) {
    values[port.name] = getDefaultValue(port)
  }
  return values
}

const STRICT_INT_PATTERN = /^[+-]?\d+$/
const STRICT_FLOAT_PATTERN = /^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$/

export function convertParam(port: WorkflowPort, raw: ParamValue): ParamValue {
  if (port.port_type === 'Int') {
    if (typeof raw === 'number') {
      if (!Number.isSafeInteger(raw)) {
        throw new Error(`Invalid Int value for "${port.name}": ${String(raw)}`)
      }
      return raw === 0 ? 0 : raw
    }
    const trimmed = String(raw).trim()
    if (!STRICT_INT_PATTERN.test(trimmed)) {
      throw new Error(`Invalid Int value for "${port.name}": ${String(raw)}`)
    }
    const parsed = Number(trimmed)
    if (!Number.isSafeInteger(parsed)) {
      throw new Error(`Invalid Int value for "${port.name}": ${String(raw)}`)
    }
    return parsed === 0 ? 0 : parsed
  }
  if (port.port_type === 'Float') {
    if (typeof raw === 'number') {
      if (!Number.isFinite(raw)) {
        throw new Error(`Invalid Float value for "${port.name}": ${String(raw)}`)
      }
      return raw === 0 ? 0 : raw
    }
    const trimmed = String(raw).trim()
    if (!STRICT_FLOAT_PATTERN.test(trimmed)) {
      throw new Error(`Invalid Float value for "${port.name}": ${String(raw)}`)
    }
    const parsed = Number(trimmed)
    if (!Number.isFinite(parsed)) {
      throw new Error(`Invalid Float value for "${port.name}": ${String(raw)}`)
    }
    return parsed === 0 ? 0 : parsed
  }
  if (port.port_type === 'Bool') return Boolean(raw)
  return String(raw)
}
