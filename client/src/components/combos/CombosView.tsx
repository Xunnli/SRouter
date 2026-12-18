import { useQuery, useQueryClient } from "@tanstack/react-query"
import { Layers, Plus } from "lucide-react"
import { useState } from "react"

import { comboListQuery, deleteCombo } from "@/api/combos"
import type { Combo } from "@/api/types"
import ActionButton from "@/components/arc/action-button/action-button"
import { Alert } from "@/components/arc/alert/alert"
import { Badge } from "@/components/arc/badge/badge"
import { Button } from "@/components/arc/button/button"
import { EmptyState } from "@/components/arc/empty-state/empty-state"
import { Skeleton } from "@/components/arc/skeleton/skeleton"
import { toast } from "@/components/arc/toast-stack/toast-stack"
import { SectionHeader } from "@/components/layout/section-header"
import ResponsiveDialog from "@/components/seavx/ResponsiveDialog"

import { ComboDialog } from "./ComboDialog"

/**
 * `/combos`: the operator's named model groups. A combo is a single model id
 * that the gateway rotates across its members and falls back through, so this
 * screen is where the group is defined and the rotation order is visible.
 */
export function CombosView() {
  const queryClient = useQueryClient()
  const { data, isPending, isError, error, refetch } = useQuery(comboListQuery)
  const [createOpen, setCreateOpen] = useState(false)
  const [editing, setEditing] = useState<Combo | null>(null)
  const [deleting, setDeleting] = useState<Combo | null>(null)

  const combos = data?.data ?? []

  async function retry() {
    const result = await refetch()
    if (result.error) throw result.error
  }

  async function confirmDelete() {
    if (!deleting) return
    try {
      await deleteCombo(deleting.id)
      await queryClient.invalidateQueries({ queryKey: ["combos"] })
      await queryClient.invalidateQueries({ queryKey: ["models"] })
      toast.success("Combo deleted")
      setDeleting(null)
    } catch (deleteError) {
      toast.error(
        deleteError instanceof Error
          ? deleteError.message
          : "Could not delete the combo."
      )
      throw deleteError
    }
  }

  return (
    <div className="flex flex-col gap-6">
      <SectionHeader
        title="Combos"
        description="Group models across providers under one name. Requests rotate through the members and fall back to the next one when a member is unreachable, out of quota, or does not serve the model."
        badge="Routing"
        actions={
          <Button
            variant="primary"
            size="sm"
            onClick={() => setCreateOpen(true)}
          >
            <Plus size={14} strokeWidth={2} aria-hidden="true" />
            Create combo
          </Button>
        }
      />

      {isPending && (
        <div className="flex flex-col gap-3">
          <span role="status" className="sr-only">
            Loading combos
          </span>
          {[0, 1, 2].map((index) => (
            <Skeleton key={index} label="Loading a combo" lines={2} />
          ))}
        </div>
      )}

      {isError && (
        <Alert tone="danger" title="Could not load combos">
          <span className="flex flex-col items-start gap-3">
            <span className="break-words">
              {error instanceof Error
                ? error.message
                : "The combos endpoint could not be reached."}
            </span>
            <ActionButton
              label="Retry"
              pendingLabel="Retrying"
              successLabel="Loaded"
              onAction={retry}
              className="!border-border !bg-surface !text-foreground"
            />
          </span>
        </Alert>
      )}

      {!isPending && !isError && combos.length === 0 && (
        <EmptyState
          icon={<Layers size={28} aria-hidden="true" />}
          title="No combos yet"
          description="Create a combo to reach several providers through one model name, with automatic fallback when one of them fails."
          action={
            <Button
              variant="primary"
              size="sm"
              onClick={() => setCreateOpen(true)}
            >
              <Plus size={14} strokeWidth={2} aria-hidden="true" />
              Create combo
            </Button>
          }
        />
      )}

      {!isPending && !isError && combos.length > 0 && (
        <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-3">
          {combos.map((combo) => (
            <article
              key={combo.id}
              className="flex min-w-0 flex-col gap-3 rounded-[var(--radius-control)] border border-border bg-surface p-4"
            >
              <header className="flex items-start justify-between gap-2">
                <div className="min-w-0">
                  <h2 className="truncate font-mono text-sm font-medium text-foreground">
                    {combo.name}
                  </h2>
                  <p className="mt-0.5 text-xs text-muted-foreground">
                    Created {new Date(combo.created_at).toLocaleDateString()}
                  </p>
                </div>
                <Badge tone="neutral" size="sm" className="shrink-0">
                  {combo.models.length} models
                </Badge>
              </header>

              <ol className="flex flex-col gap-1.5">
                {combo.models.map((member, index) => (
                  <li
                    key={member}
                    className="flex min-w-0 items-center gap-2 text-xs"
                  >
                    <span className="flex size-5 shrink-0 items-center justify-center rounded-full bg-foreground/5 font-mono text-[10px] text-muted-foreground">
                      {index + 1}
                    </span>
                    <span className="truncate font-mono text-foreground">
                      {member}
                    </span>
                  </li>
                ))}
              </ol>

              <footer className="mt-auto flex justify-end gap-2 border-t border-border pt-3">
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => setEditing(combo)}
                >
                  Edit
                </Button>
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => setDeleting(combo)}
                >
                  Delete
                </Button>
              </footer>
            </article>
          ))}
        </div>
      )}

      <ComboDialog
        open={createOpen}
        onOpenChange={setCreateOpen}
        combo={null}
      />
      <ComboDialog
        open={editing !== null}
        onOpenChange={(open) => !open && setEditing(null)}
        combo={editing}
      />

      <ResponsiveDialog
        open={deleting !== null}
        onOpenChange={(open) => !open && setDeleting(null)}
        title="Delete combo"
        description={
          deleting
            ? `Requests naming '${deleting.name}' will stop resolving once it is deleted.`
            : undefined
        }
        className="sm:max-w-md"
      >
        <div className="flex flex-col-reverse gap-2 pt-1 sm:flex-row sm:justify-end">
          <Button
            type="button"
            variant="secondary"
            size="md"
            onClick={() => setDeleting(null)}
          >
            Cancel
          </Button>
          <ActionButton
            label="Delete combo"
            pendingLabel="Deleting"
            successLabel="Deleted"
            onAction={confirmDelete}
            className="w-full sm:w-auto"
          />
        </div>
      </ResponsiveDialog>
    </div>
  )
}
