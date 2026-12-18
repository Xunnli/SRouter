import { useQuery, useQueryClient } from "@tanstack/react-query"
import { useState } from "react"

import { comboListQuery, createCombo, updateCombo } from "@/api/combos"
import { modelListQuery } from "@/api/models"
import { providersListQuery } from "@/api/providers"
import type { Combo } from "@/api/types"
import ActionButton from "@/components/arc/action-button/action-button"
import { Alert } from "@/components/arc/alert/alert"
import { Button } from "@/components/arc/button/button"
import { DialogClose } from "@/components/arc/dialog/dialog"
import { FloatingField } from "@/components/arc/floating-field/floating-field"
import {
  MultiSelect,
  type MultiSelectOption,
} from "@/components/arc/multi-select/multi-select"
import { Skeleton } from "@/components/arc/skeleton/skeleton"
import { toast } from "@/components/arc/toast-stack/toast-stack"
import ResponsiveDialog from "@/components/seavx/ResponsiveDialog"

type ComboDialogProps = {
  open: boolean
  onOpenChange: (open: boolean) => void
  /** The combo to edit, or `null` to create one. */
  combo: Combo | null
}

/**
 * Creates or edits a combo. The member order is the rotation order: selections
 * are kept in the order they were picked, and the picker only offers models
 * whose provider has an active connection.
 */
export function ComboDialog({ open, onOpenChange, combo }: ComboDialogProps) {
  const queryClient = useQueryClient()
  const { data: modelList, isPending: modelsPending } = useQuery(modelListQuery)
  const { data: comboList } = useQuery(comboListQuery)
  const { data: providerList, isPending: providersPending } =
    useQuery(providersListQuery)
  const [name, setName] = useState("")
  const [members, setMembers] = useState<string[]>([])
  const [failure, setFailure] = useState<string | null>(null)
  const [seedKey, setSeedKey] = useState<string | null>(null)

  // The dialog stays mounted so its exit animation can run; reopening it for
  // another combo re-seeds the draft. Seeding during render (guarded by the
  // last seeded id) is the pattern the key dialogs use too.
  const draftKey = open ? (combo?.id ?? "create") : null
  if (draftKey !== null && draftKey !== seedKey) {
    setSeedKey(draftKey)
    setName(combo?.name ?? "")
    setMembers(combo?.models ?? [])
    setFailure(null)
  }

  function handleOpenChange(nextOpen: boolean) {
    if (!nextOpen) {
      setSeedKey(null)
      setFailure(null)
    }
    onOpenChange(nextOpen)
  }

  // A combo is requestable like a model, so the model list contains every
  // combo too. Offering one here would build a nested combo, which the server
  // refuses.
  const comboNames = new Set(
    (comboList?.data ?? []).map((entry) => entry.name.toLowerCase())
  )
  // The catalog lists every registered driver, authenticated or not. A member
  // has to route, so only providers with at least one enabled connection are
  // offered: the model prefix is the provider alias.
  const connectedAliases = new Set(
    (providerList?.data ?? [])
      .filter((provider) => provider.status.connected_count > 0)
      .map((provider) => provider.alias.toLowerCase())
  )
  const modelOptions: MultiSelectOption[] = (modelList?.data ?? [])
    .filter((entry) => {
      if (comboNames.has(entry.id.toLowerCase())) return false
      const prefix = entry.id.includes("/")
        ? entry.id.split("/")[0]!
        : entry.owned_by
      return connectedAliases.has(prefix.toLowerCase())
    })
    .map((entry) => ({
      value: entry.id,
      label: entry.id,
      category:
        entry.owned_by.charAt(0).toUpperCase() + entry.owned_by.slice(1),
    }))

  const canSubmit = name.trim().length > 0 && members.length > 0

  async function submit() {
    if (!canSubmit) {
      throw new Error("Name the combo and choose at least one model.")
    }

    try {
      const input = { name: name.trim(), models: members }
      if (combo) {
        await updateCombo(combo.id, input)
      } else {
        await createCombo(input)
      }
      // A combo is listed as a model, so the catalog is stale too.
      await queryClient.invalidateQueries({ queryKey: ["combos"] })
      await queryClient.invalidateQueries({ queryKey: ["models"] })
      toast.success(combo ? "Combo updated" : "Combo created")
      handleOpenChange(false)
    } catch (error) {
      setFailure(
        error instanceof Error ? error.message : "Could not save the combo."
      )
      throw error
    }
  }

  return (
    <ResponsiveDialog
      open={open}
      onOpenChange={handleOpenChange}
      title={combo ? "Edit combo" : "Create combo"}
      description="One model name that fans out across providers: requests rotate through the members in this order and fall back to the next one when a member fails."
      className="sm:max-w-lg"
    >
      <form
        onSubmit={(event) => event.preventDefault()}
        className="flex flex-col gap-4"
      >
        <FloatingField
          label="Combo name"
          description="The model id clients send. It cannot contain '/' or shadow an existing model."
          requiredMark
          value={name}
          onChange={(event) => setName(event.target.value)}
        />

        <div className="flex flex-col gap-2">
          {modelsPending || providersPending ? (
            <Skeleton label="Loading the models" lines={2} />
          ) : (
            <>
              <MultiSelect
                label="Members"
                options={modelOptions}
                value={members}
                onValueChange={setMembers}
                placeholder="Choose models"
                searchPlaceholder="Search models or providers..."
                description="The pick order is the rotation order: the first pick is tried first, and a failing member falls back to the next."
              />
              {modelOptions.length === 0 && (
                <Alert tone="info" title="No connected providers">
                  Connect a provider first: only models from providers with an
                  active connection can be combo members.
                </Alert>
              )}
              {members.length > 0 && (
                <ol className="flex flex-col gap-1">
                  {members.map((member, index) => (
                    <li
                      key={member}
                      className="flex min-w-0 items-center gap-2 text-xs text-muted-foreground"
                    >
                      <span className="flex size-4 shrink-0 items-center justify-center rounded-full bg-foreground/5 font-mono text-[10px]">
                        {index + 1}
                      </span>
                      <span className="truncate font-mono text-foreground">
                        {member}
                      </span>
                    </li>
                  ))}
                </ol>
              )}
            </>
          )}
        </div>

        {failure !== null && (
          <Alert tone="danger" title="Could not save the combo">
            {failure}
          </Alert>
        )}

        <div className="flex flex-col-reverse gap-2 pt-1 sm:flex-row sm:justify-end">
          <DialogClose asChild>
            <Button type="button" variant="secondary" size="md">
              Cancel
            </Button>
          </DialogClose>
          <ActionButton
            type="button"
            label={combo ? "Save changes" : "Create combo"}
            pendingLabel="Saving"
            successLabel="Saved"
            onAction={submit}
            disabled={!canSubmit}
            className="w-full sm:w-auto"
          />
        </div>
      </form>
    </ResponsiveDialog>
  )
}
