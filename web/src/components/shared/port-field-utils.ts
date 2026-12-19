import type { Workflow, WorkflowPort } from '@/types'

export type ParamValue = string | number | boolean

/**
 * Read a value keyed by a user-chosen name. A plain object answers names such
 * as `constructor` from its prototype, so only own properties count.
 */
export function ownValue<T>(record: Record<string, T>, key: string): T | undefined {
  return Object.hasOwn(record, key) ? record[key] : undefined
}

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
  return Object.fromEntries(inputs.map((port) => [port.name, getDefaultValue(port)]))
}

const STRICT_INT_PATTERN = /^[+-]?\d+$/
const STRICT_FLOAT_PATTERN = /^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$/

export class InvalidParamError extends Error {
  readonly portName: string
  readonly portType: 'Int' | 'Float'

  constructor(portName: string, portType: 'Int' | 'Float', raw: ParamValue) {
    super(`Invalid ${portType} value for "${portName}": ${String(raw)}`)
    this.name = 'InvalidParamError'
    this.portName = portName
    this.portType = portType
  }
}

export function convertParam(port: WorkflowPort, value: ParamValue): ParamValue {
  // A blank numeric field falls back to the port default, as BatchPanel does for blank cells.
  const raw =
    (port.port_type === 'Int' || port.port_type === 'Float') &&
    typeof value === 'string' &&
    value.trim() === '' &&
    port.default_value != null
      ? String(port.default_value)
      : value
  if (port.port_type === 'Int') {
    if (typeof raw === 'number') {
      if (!Number.isSafeInteger(raw)) {
        throw new InvalidParamError(port.name, 'Int', raw)
      }
      return raw === 0 ? 0 : raw
    }
    const trimmed = String(raw).trim()
    if (!STRICT_INT_PATTERN.test(trimmed)) {
      throw new InvalidParamError(port.name, 'Int', raw)
    }
    const parsed = Number(trimmed)
    if (!Number.isSafeInteger(parsed)) {
      throw new InvalidParamError(port.name, 'Int', raw)
    }
    return parsed === 0 ? 0 : parsed
  }
  if (port.port_type === 'Float') {
    if (typeof raw === 'number') {
      if (!Number.isFinite(raw)) {
        throw new InvalidParamError(port.name, 'Float', raw)
      }
      return raw === 0 ? 0 : raw
    }
    const trimmed = String(raw).trim()
    if (!STRICT_FLOAT_PATTERN.test(trimmed)) {
      throw new InvalidParamError(port.name, 'Float', raw)
    }
    const parsed = Number(trimmed)
    if (!Number.isFinite(parsed)) {
      throw new InvalidParamError(port.name, 'Float', raw)
    }
    return parsed === 0 ? 0 : parsed
  }
  if (port.port_type === 'Bool') return Boolean(raw)
  return String(raw)
}

/** Params a WorkflowInput node keeps for its configuration; a run value never replaces them. */
const RESERVED_INPUT_PARAMS = new Set(['ports', 'interface_inputs', 'interface_outputs'])

function declaredPortNames(params: Record<string, unknown>): string[] {
  const ports = params.ports
  if (!Array.isArray(ports)) return []
  return ports.flatMap((port: unknown) =>
    port && typeof port === 'object' && 'name' in port && typeof port.name === 'string'
      ? [port.name]
      : [],
  )
}

/**
 * The workflow with the run's input values set on its WorkflowInput nodes.
 * Each node receives only the values of the ports it declares, so with several
 * input nodes none is given another's inputs, and a value never replaces the
 * node's own configuration.
 */
export function applyWorkflowInputValues(
  workflow: Workflow,
  inputs: WorkflowPort[],
  values: Record<string, ParamValue>,
): Workflow {
  const portsByName = new Map(inputs.map((port) => [port.name, port]))
  return {
    ...workflow,
    nodes: workflow.nodes.map((node) => {
      if (node.node_type !== 'WorkflowInput') return node
      const injected = declaredPortNames(node.params).flatMap((name) => {
        const port = portsByName.get(name)
        if (!port || RESERVED_INPUT_PARAMS.has(name)) return []
        return [[name, convertParam(port, ownValue(values, name) ?? getDefaultValue(port))] as const]
      })
      return { ...node, params: Object.fromEntries([...Object.entries(node.params), ...injected]) }
    }),
  }
}
