import { createFileRoute } from "@tanstack/react-router"

import { CombosView } from "@/components/combos/CombosView"

export const Route = createFileRoute("/_authenticated/combos")({
  head: () => ({ meta: [{ title: "SRouter - Combos" }] }),
  component: CombosPage,
})

function CombosPage() {
  return <CombosView />
}
