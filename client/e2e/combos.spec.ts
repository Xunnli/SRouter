// Combos are a routing surface: one model name over several provider models.
// The spec drives the whole operator loop through the real gateway, so the
// dialog, the list, and the deletes are exercised against the seeded provider.
import { expect, test } from "@playwright/test"

const COMBO_NAME = "e2e-combo"
const RENAMED = "e2e-combo-renamed"

test.describe("combos", () => {
  test("creates, edits, and deletes a combo", async ({ page }) => {
    await page.goto("/combos")
    await expect(page.getByRole("heading", { name: "Combos" })).toBeVisible()

    // Create: two members, picked in rotation order through the searchable
    // picker.
    await page.getByRole("button", { name: "Create combo" }).first().click()
    await page.getByLabel("Combo name").fill(COMBO_NAME)

    await page.getByRole("button", { name: /^Members/ }).click()
    const search = page.getByPlaceholder("Search models or providers...")
    // The catalog lists every registered driver, but a provider with no
    // connection cannot serve a request, so its models are not offered.
    await search.fill("big-pickle")
    await expect(page.getByText('No models match "big-pickle"')).toBeVisible()
    await search.fill("gpt-4o-mini")
    await page.getByRole("option", { name: "mock/gpt-4o-mini" }).click()
    await search.fill("gpt-e2e")
    await page.getByRole("option", { name: "mock/gpt-e2e" }).click()
    // Escape would reach the dialog and close it, so the trigger closes the
    // menu instead.
    await page.getByRole("button", { name: /^Members/ }).click()

    await page.getByRole("button", { name: "Create combo" }).last().click()

    const card = page
      .getByRole("article")
      .filter({ has: page.getByRole("heading", { name: COMBO_NAME }) })
    await expect(card).toBeVisible()
    await expect(card.getByText("mock/gpt-4o-mini")).toBeVisible()
    await expect(card.getByText("mock/gpt-e2e")).toBeVisible()

    // Edit: rename the combo without touching its members.
    await card.getByRole("button", { name: "Edit" }).click()
    await page.getByLabel("Combo name").fill(RENAMED)
    await page.getByRole("button", { name: "Save changes" }).click()

    const renamed = page
      .getByRole("article")
      .filter({ has: page.getByRole("heading", { name: RENAMED }) })
    await expect(renamed).toBeVisible()

    // Delete: the confirm dialog names the combo and removes the card.
    await renamed.getByRole("button", { name: "Delete" }).click()
    await page.getByRole("button", { name: "Delete combo" }).click()

    await expect(renamed).toHaveCount(0)
  })

  test("refuses a combo name that shadows a model", async ({ page }) => {
    await page.goto("/combos")

    await page.getByRole("button", { name: "Create combo" }).first().click()
    await page.getByLabel("Combo name").fill("gpt-4o-mini")
    await page.getByRole("button", { name: /^Members/ }).click()
    await page.getByRole("option", { name: "mock/gpt-4o-mini" }).click()
    await page.getByRole("button", { name: /^Members/ }).click()
    await page.getByRole("button", { name: "Create combo" }).last().click()

    await expect(
      page.getByText(/already exists; choose another combo name/)
    ).toBeVisible()
  })
})
