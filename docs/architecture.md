# Tagatoni System Architecture & Design

This document details the system design, purpose, architectural decisions, and error-handling strategies of the **Tagatoni** recipe audit agent.

---

## 1. Purpose

Tagatoni is a background daemon designed to automatically audit recipes posted in the Jorbites ecosystem. Using AI, it populates missing metadata required for SEO optimization and a better consumer user experience:
- **Calories**: An estimated count of calories (`kcal`) per serving.
- **Recipe Cuisine**: Classification of cuisine origin (e.g., Italian, Spanish, Mexican, Mediterranean).
- **Recipe Yield**: Estimates the yield/servings of the recipe (e.g. `4`).
- **Difficulty**: Strict 3-tier culinary complexity classification (`Easy`, `Medium`, `Hard`).
- **Nutritional Information (per serving)**: `protein` (g), `carbohydrates` (g), `fat` (g), `saturatedFat` (g), `fiber` (g), `sugar` (g), and `sodium` (mg).
- **Dietary & Lifestyle Tags**: Multi-label canonical classification across eating styles (`vegan`, `vegetarian`, `pescatarian`, `mediterranean`, `halal`, `kosher`) and practical cooking tags (`meal-prep`, `budget-friendly`, `one-pot`, `comfort-food`, `kid-friendly`, `spicy`).
- **Allergens (EU-14)**: Canonical EU-14 allergen detection (`gluten`, `crustaceans`, `eggs`, `fish`, `peanuts`, `soy`, `milk`, `nuts`, `celery`, `mustard`, `sesame`, `sulphites`, `lupin`, `molluscs`), covering both direct and implicit/composite ingredients.
- **Meal Planning Types (`mealTypes`)**: Multi-label meal slot classification (`breakfast`, `lunch`, `snack`, `dinner`) calibrated for Mediterranean/Spanish/Catalan eating habits (`es`/`ca`/`en`), returning `[]` for non-meal standalone components (sauces, condiments, base doughs).
- **Gantt Table**: A visual cooking-flow matrix organizing ingredients as rows and cooking actions as column spans.

---

## 2. Architecture & Data Flow

Tagatoni runs as an always-on background process, interacting with MongoDB, Turso, the Gemini Interactions API, and SMTP servers.

### High-Level Flow Diagram

```mermaid
graph TD
    A[Start Loop] --> B[Turso: Fetch blocked error recipe IDs]
    B --> C[Fetch recipe from MongoDB where _id NOT IN blocked AND any audited field IS NULL]
    C -- None found --> D[Sleep 10 minutes] --> A
    C -- Recipe found --> E{Turso: Needs Processing?}
    E -- No (Ok/Skipped/Error Cooldown) --> A
    E -- Yes --> F{MongoDB: Already filled?}
    F -- Yes --> G[Mark Skipped in Turso] --> A
    F -- No --> H[Call Gemini Interactions API]
    H -- Success & Valid --> I[Update MongoDB with metadata] --> J[Mark OK in Turso] --> K[Sleep 60s] --> A
    H -- Failure (All retries) --> L[Mark Error in Turso] --> M[Send SMTP Alert] --> K --> A
```

---

## 3. Database Integrations

### MongoDB (Core Data Store)
Tagatoni reads recipes directly from Jorbites' primary MongoDB store.
- **Query**: Searches for recipes where any managed field (`calories`, `recipeCuisine`, `recipeYield`, `ganttTable`, `difficulty`, `protein`, `carbohydrates`, `fat`, `saturatedFat`, `fiber`, `sugar`, `sodium`, `dietaryTags`, `allergens`, or `mealTypes`) is missing/null, while excluding locked `error` IDs via `_id: { $nin: excluded_ids }`.
- **Update**: Enriches the document using the `$set` operator. Only fields that were missing in the original document are set; existing non-null fields are preserved and never overwritten.

### Turso (Audit & State Preservation)
To keep the audit process robust, scalable, and independent of MongoDB query limits, we maintain an audit log in **Turso (libSQL)**.
- **Table Structure**:
  ```sql
  CREATE TABLE IF NOT EXISTS audited_recipes (
    recipe_id TEXT PRIMARY KEY,
    status TEXT NOT NULL,          -- "ok" | "skipped" | "error"
    retry_count INTEGER NOT NULL,  -- increments on failure
    last_attempt TEXT NOT NULL,    -- ISO-8601 timestamp
    error_msg TEXT                 -- contains the error cause
  )
  ```
- **State Flow**:
  - `ok`: Recipe successfully audited.
  - `skipped`: Recipe already has all targeted fields filled (avoids double auditing).
  - `error`: Failed to process. A cooldown period must pass before retrying.
- **Triggering a Partial Re-Audit**: When new fields are added to Tagatoni, reset previously completed records in Turso:
  ```sql
  DELETE FROM audited_recipes WHERE status IN ('ok', 'skipped');
  ```
  Tagatoni will automatically request only the newly missing fields from Gemini while preserving existing metadata in MongoDB.

---

## 4. Gemini 3.5 Flash Interactions API Integration

Tagatoni uses the **Interactions API** (`/v1beta/interactions`) to obtain structured output representing the metadata.
- **Dynamic Prompt & Partial Field Auditing**: Tagatoni checks which specific fields are missing for the recipe and dynamically generates a prompt requesting only those missing fields. Existing metadata (`minutes`, `method`, `calories`, `recipeYield`) is included as read-only context so newly estimated macros remain mathematically consistent with existing calories and yield.
- **Thinking Configuration**: The agent specifies `"thinking_level": "minimal"` to match free-tier guidelines.
- **Output Constraints**: A dynamically constructed JSON schema guarantees that the model returns only the JSON structure for the requested missing fields, enforcing strict enum lists for `recipeCuisine`, `difficulty`, `dietaryTags`, `allergens`, and `mealTypes`.
- **Validation & Sanitization**: Before updating MongoDB, Tagatoni verifies that all requested fields are present and valid (non-negative integers for nutrition, positive yield, allowed enums for cuisine/difficulty, deduplicated allowed values for `dietaryTags`, `allergens`, and `mealTypes`).

---

## 5. Resilience & Fault Tolerance

- **Rate-Limit Pause (`429 Too Many Requests`)**: When the Gemini API returns HTTP `429` (such as exhausting the Free Tier daily request quota), Tagatoni immediately breaks out of the retry loop without marking the recipe as `error` or sending an alert email, parses the server's retry duration (`Retry-After` header, `retryDelay`, or `"Please retry in ..."` body hint) plus a 60s safety buffer (or falls back to `24` hours via `RATE_LIMIT_FALLBACK_SLEEP_HOURS`), and pauses the entire audit loop until the quota resets.
- **Exponential Backoff**: If the Gemini API returns a transient non-429 error (such as `503 Service Unavailable` or network issues), the client retries up to 3 times per recipe (5s, 10s backoff intervals).
- **Error Cooldown & Retries**: When a recipe fails after all backoff retries, it is marked as `error` in Turso and excluded via `$nin` during its `24`-hour cooldown so it cannot stall remaining recipes. It will be retried up to `3` times before being permanently locked.
- **SMTP Notification**: When a recipe exhausts all retries, the agent sends an alert email containing the error reason and recipe details, helping administrators troubleshoot issues.
