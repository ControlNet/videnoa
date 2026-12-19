import { useEffect, useRef, useState, useSyncExternalStore } from "react"

import { type ApiClient, ApiClientError } from "../api/client"
import {
  type Task,
  type TaskList,
  type TaskStatusCounts,
  taskListSchema,
  taskStatusCountsSchema,
} from "../api/taskSchemas"
import { appInvalidationStore } from "../events/store"
import { deltasSince } from "../events/deltas"
import { appTaskUpdateStore } from "../events/taskUpdates"
import { canMergeTaskUpdate, matchesTaskQuery } from "./model"
import { type TaskQuery, taskPagePath } from "./query"

export type TasksData = {
  readonly page: TaskList | null
  readonly counts: TaskStatusCounts | null
  readonly error: string | null
  /** A read is in flight and no page for the current query is shown yet. */
  readonly loading: boolean
  /** A read is in flight behind a page already shown for the current query. */
  readonly refreshing: boolean
  readonly retry: () => void
}

type LoadedTaskPage = {
  readonly path: string
  readonly page: TaskList
}

type DeltaReconciliation =
  | { readonly kind: "unchanged" }
  | { readonly kind: "merged"; readonly page: TaskList }
  | { readonly kind: "refetch" }

function reconcileTaskDeltas(
  page: TaskList,
  values: readonly Task[],
  query: TaskQuery,
): DeltaReconciliation {
  let items = page.items
  for (const incoming of values) {
    const current = items.find((task) => task.id === incoming.id)
    if (current === undefined) {
      // A match may join this page. A non-match may be leaving an off-page
      // slot of this filter, which shifts the total and this page's rows; that
      // can only happen when the filter has rows beyond the ones shown.
      if (matchesTaskQuery(incoming, query) || page.total > page.items.length) {
        return { kind: "refetch" }
      }
      continue
    }
    if (incoming.version <= current.version) continue
    if (!canMergeTaskUpdate(current, incoming, query)) {
      return { kind: "refetch" }
    }
    items = items.map((task) => (task.id === incoming.id ? incoming : task))
  }
  if (items === page.items) return { kind: "unchanged" }
  return { kind: "merged", page: { ...page, items } }
}

export function useTasksData(apiClient: ApiClient, query: TaskQuery): TasksData {
  const invalidation = useSyncExternalStore(appInvalidationStore.subscribe, appInvalidationStore.snapshot)
  const update = useSyncExternalStore(appTaskUpdateStore.subscribe, appTaskUpdateStore.snapshot)
  const pagePath = taskPagePath(query)
  const [loadedPage, setLoadedPage] = useState<LoadedTaskPage | null>(null)
  const [counts, setCounts] = useState<TaskStatusCounts | null>(null)
  const [countsError, setCountsError] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [loading, setLoading] = useState(true)
  const [retryGeneration, setRetryGeneration] = useState(0)
  const [countsRetryGeneration, setCountsRetryGeneration] = useState(0)
  const appliedUpdateGeneration = useRef(appTaskUpdateStore.snapshot().generation)
  const inFlightPageRequest = useRef(true)
  const queryRef = useRef(query)
  useEffect(() => {
    queryRef.current = query
  }, [query])

  useEffect(() => {
    void invalidation.generation
    void retryGeneration
    const controller = new AbortController()
    const requestStartGeneration = appTaskUpdateStore.snapshot().generation
    inFlightPageRequest.current = true
    /*
     * The rendered page is deliberately left in place while this read is in
     * flight.
     *
     * `page` below already resolves to null whenever the loaded path is not the
     * requested one, so clearing it was redundant for a query change -- and for
     * a refresh of the same query it was destructive. A task status change
     * refuses the in-place merge and refetches, so clearing first tore down
     * every row, mounted loading skeletons in their place, and then rebuilt the
     * table: on a page of fifty rows that measured 58 rows destroyed and 116
     * childList mutations for one row changing status. Keeping the rows lets
     * React reconcile the one that actually changed.
     */
    queueMicrotask(() => {
      if (!controller.signal.aborted) {
        setLoading(true)
        setError(null)
      }
    })
    void apiClient.request(pagePath, { schema: taskListSchema, signal: controller.signal }).then(
      (nextPage) => {
        if (controller.signal.aborted) return
        const latestUpdate = appTaskUpdateStore.snapshot()
        if (latestUpdate.generation > requestStartGeneration) {
          const { values, complete } = deltasSince(latestUpdate.recent, requestStartGeneration)
          appliedUpdateGeneration.current = latestUpdate.generation
          const reconciled = complete ? reconcileTaskDeltas(nextPage, values, queryRef.current) : null
          if (reconciled === null || reconciled.kind === "refetch") {
            // Show this answer while the trailing read runs: under a sort that
            // never merges in place, discarding it left the page empty for as
            // long as progress kept arriving.
            setLoadedPage({ path: pagePath, page: nextPage })
            setRetryGeneration((generation) => generation + 1)
            return
          }
          inFlightPageRequest.current = false
          setLoadedPage({
            path: pagePath,
            page: reconciled.kind === "merged" ? reconciled.page : nextPage,
          })
          setLoading(false)
          return
        }
        inFlightPageRequest.current = false
        if (appliedUpdateGeneration.current < requestStartGeneration) {
          appliedUpdateGeneration.current = requestStartGeneration
        }
        setLoadedPage({ path: pagePath, page: nextPage })
        setLoading(false)
      },
      (reason: unknown) => {
        if (controller.signal.aborted) return
        inFlightPageRequest.current = false
        if (reason instanceof ApiClientError) {
          setError(messageFor(reason))
          setLoading(false)
          return
        }
        setError("Controller could not load task history.")
        setLoading(false)
      },
    )
    return () => controller.abort()
  }, [apiClient, invalidation.generation, pagePath, retryGeneration])

  // Global counters are independent of page membership. Keep one read in flight
  // and coalesce events into a trailing refresh, even during continuous progress.
  useEffect(() => {
    void invalidation.generation
    void countsRetryGeneration
    const controller = new AbortController()
    let timer: ReturnType<typeof setTimeout> | undefined
    let loadingCounts = false
    let dirty = false

    function schedule() {
      if (loadingCounts || timer !== undefined || controller.signal.aborted) return
      timer = setTimeout(() => {
        timer = undefined
        dirty = false
        void load()
      }, 1000)
    }

    async function load() {
      loadingCounts = true
      try {
        const nextCounts = await apiClient.request("api/status-counts", { schema: taskStatusCountsSchema, signal: controller.signal })
        if (controller.signal.aborted) return
        setCounts(nextCounts)
        setCountsError(null)
      } catch (reason) {
        if (controller.signal.aborted) return
        setCountsError(reason instanceof ApiClientError ? messageFor(reason) : "Controller could not load task counts.")
      } finally {
        loadingCounts = false
        if (dirty) schedule()
      }
    }

    const unsubscribe = appTaskUpdateStore.subscribe(() => {
      dirty = true
      schedule()
    })
    void load()
    return () => { controller.abort(); unsubscribe(); clearTimeout(timer) }
  }, [apiClient, invalidation.generation, countsRetryGeneration])

  const page = loadedPage?.path === pagePath ? loadedPage.page : null

  useEffect(() => {
    // Defer events that arrive while a page GET is in flight: when that GET
    // resolves, it replays everything since `requestStartGeneration` against
    // the returned snapshot and coalesces membership/order changes into one
    // refetch instead of dropping off-filter exits.
    if (loading || inFlightPageRequest.current) return
    const applied = appliedUpdateGeneration.current
    if (update.generation <= applied) return
    appliedUpdateGeneration.current = update.generation
    const { values, complete } = deltasSince(update.recent, applied)
    const refetch = () => queueMicrotask(() => setRetryGeneration((generation) => generation + 1))
    if (!complete) {
      refetch()
      return
    }
    if (page === null) {
      if (values.some((incoming) => matchesTaskQuery(incoming, query))) refetch()
      return
    }
    const reconciled = reconcileTaskDeltas(page, values, query)
    if (reconciled.kind === "refetch") {
      refetch()
      return
    }
    if (reconciled.kind === "unchanged") return
    queueMicrotask(() => setLoadedPage({ path: pagePath, page: reconciled.page }))
  }, [loading, page, pagePath, query, update.generation, update.recent])

  return {
    page,
    counts,
    error: error ?? countsError,
    loading: loading && page === null,
    refreshing: loading && page !== null,
    retry: () => {
      setRetryGeneration((generation) => generation + 1)
      setCountsRetryGeneration((generation) => generation + 1)
    },
  }
}

function messageFor(error: ApiClientError): string {
  switch (error.code) {
    case "malformed_response":
      return "Controller returned invalid task data."
    case "network_failure":
      return "Controller could not be reached."
    case "unauthorized":
      return "The Controller session expired."
    case "forbidden":
    case "rate_limited":
    case "http_error":
    case "internal":
    case "internal_error":
    case "invalid_request":
    case "not_found":
    case "conflict":
    case "publication_ambiguous":
    case "remote_state_ambiguous":
    case "unavailable":
      return "Controller could not load task history."
  }
}
