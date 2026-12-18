import { queryOptions } from "@tanstack/react-query"

import { request } from "./client"
import type { Combo, ComboInput, ComboListResponse } from "./types"

/**
 * `GET /v1/combos`. Admin session only. A combo id is requestable like a
 * model, so the list feeds both this screen and the member pickers, which must
 * not offer a combo as a member of another.
 */
export const comboListQuery = queryOptions({
  queryKey: ["combos", "list"] as const,
  queryFn: ({ signal }) => request<ComboListResponse>("/v1/combos", { signal }),
  staleTime: 15_000,
})

/** `POST /v1/combos`. The name must not shadow a model or another combo. */
export function createCombo(input: ComboInput) {
  return request<Combo>("/v1/combos", { method: "POST", body: input })
}

/** `PATCH /v1/combos/{id}`. Absent fields are left untouched. */
export function updateCombo(comboID: string, input: ComboInput) {
  return request<Combo>(`/v1/combos/${encodeURIComponent(comboID)}`, {
    method: "PATCH",
    body: input,
  })
}

/** `DELETE /v1/combos/{id}`. The name stops resolving on the next request. */
export function deleteCombo(comboID: string) {
  return request<{ deleted: boolean }>(
    `/v1/combos/${encodeURIComponent(comboID)}`,
    { method: "DELETE" }
  )
}
