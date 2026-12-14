use crate::model::recipe::Recipe;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

pub const RATE_LIMIT_BUFFER_SECS: u64 = 60;
pub const DEFAULT_RATE_LIMIT_FALLBACK_HOURS: u64 = 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeminiError {
    /// HTTP 429 Too Many Requests.
    RateLimited {
        /// Wait duration parsed from `Retry-After` header or error body, if present.
        retry_after: Option<Duration>,
        /// Full error message for logging.
        message: String,
    },
    /// Any other HTTP, network, parsing, or validation error.
    Other(String),
}

impl fmt::Display for GeminiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GeminiError::RateLimited { message, .. } => write!(f, "{}", message),
            GeminiError::Other(message) => write!(f, "{}", message),
        }
    }
}

impl std::error::Error for GeminiError {}

/// Parses an HTTP `Retry-After` header value (either integer seconds or an RFC 2822 HTTP-date).
pub fn parse_retry_after_header(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(secs) = trimmed.parse::<u64>() {
        return if secs > 0 {
            Some(Duration::from_secs(secs))
        } else {
            None
        };
    }

    if let Ok(target) = DateTime::parse_from_rfc2822(trimmed) {
        let diff = target.with_timezone(&Utc).signed_duration_since(now);
        if let Ok(std_dur) = diff.to_std() {
            if !std_dur.is_zero() {
                return Some(std_dur);
            }
        }
    }

    None
}

/// Parses a leading duration expression such as `"15h9m56s"`, `"15h 9m 56s"`, `"54596.5s"`,
/// `"1d2h30m"`, or `"500ms"` into a `Duration` (rounded up to whole seconds).
pub fn parse_duration_prefix(input: &str) -> Option<Duration> {
    let bytes = input.as_bytes();
    let mut pos = 0;

    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }

    let mut total_secs = 0.0_f64;
    let mut parsed_any = false;

    while pos < bytes.len() {
        let mut cursor = pos;
        if parsed_any {
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
        }

        if cursor >= bytes.len() || !bytes[cursor].is_ascii_digit() {
            break;
        }

        let num_start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
        if cursor < bytes.len() && bytes[cursor] == b'.' {
            let dot_pos = cursor;
            cursor += 1;
            if cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                    cursor += 1;
                }
            } else {
                cursor = dot_pos;
            }
        }

        let num_str = &input[num_start..cursor];
        let val: f64 = match num_str.parse::<f64>() {
            Ok(v) if v.is_finite() && v >= 0.0 => v,
            _ => break,
        };

        let unit_start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_alphabetic() {
            cursor += 1;
        }

        if unit_start == cursor {
            break;
        }

        let unit = input[unit_start..cursor].to_ascii_lowercase();
        let multiplier = match unit.as_str() {
            "d" | "day" | "days" => 86_400.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
            "ms" => 0.001,
            _ => break,
        };

        total_secs += val * multiplier;
        parsed_any = true;
        pos = cursor;
    }

    if !parsed_any || total_secs <= 0.0 || !total_secs.is_finite() {
        return None;
    }

    Some(Duration::from_secs(total_secs.ceil() as u64))
}

fn parse_retry_in_text(text: &str) -> Option<Duration> {
    let lower = text.to_ascii_lowercase();
    for needle in ["retry in ", "try again in "] {
        if let Some(idx) = lower.find(needle) {
            let after = &text[idx + needle.len()..];
            if let Some(dur) = parse_duration_prefix(after) {
                return Some(dur);
            }
        }
    }
    None
}

/// Extracts a retry duration from a Gemini API 429 error body, supporting both
/// `"Please retry in <duration>"` messages and Google RPC `RetryInfo.retryDelay`.
pub fn parse_retry_after_from_body(body: &str) -> Option<Duration> {
    if let Ok(json_val) = serde_json::from_str::<Value>(body) {
        if let Some(details) = json_val
            .get("error")
            .and_then(|e| e.get("details"))
            .and_then(|d| d.as_array())
        {
            for detail in details {
                if let Some(delay) = detail.get("retryDelay").and_then(|v| v.as_str()) {
                    if let Some(dur) = parse_duration_prefix(delay) {
                        return Some(dur);
                    }
                }
            }
        }

        if let Some(msg) = json_val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
        {
            if let Some(dur) = parse_retry_in_text(msg) {
                return Some(dur);
            }
        }
    }

    parse_retry_in_text(body)
}

/// Computes the total sleep duration after a 429 rate-limit response.
/// Uses the server-provided `retry_after` plus a safety buffer when available,
/// otherwise falls back to `fallback_hours` (default 24h, waiting until the next day).
pub fn compute_rate_limit_wait(
    retry_after: Option<Duration>,
    fallback_hours: u64,
    buffer_secs: u64,
) -> Duration {
    match retry_after {
        Some(d) if !d.is_zero() => d.saturating_add(Duration::from_secs(buffer_secs)),
        _ => Duration::from_secs(fallback_hours.max(1).saturating_mul(3_600)),
    }
}

/// Formats a `Duration` as a concise human-readable string (e.g., `"15h 10m 56s"`).
pub fn format_duration(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    let hours = total_secs / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;

    if hours > 0 {
        format!("{}h {}m {}s", hours, minutes, secs)
    } else if minutes > 0 {
        format!("{}m {}s", minutes, secs)
    } else {
        format!("{}s", secs)
    }
}

pub const ALLOWED_DIFFICULTIES: &[&str] = &["Easy", "Medium", "Hard"];

pub const ALLOWED_DIETARY_TAGS: &[&str] = &[
    "vegan",
    "vegetarian",
    "pescatarian",
    "mediterranean",
    "halal",
    "kosher",
    "meal-prep",
    "budget-friendly",
    "one-pot",
    "comfort-food",
    "kid-friendly",
    "spicy",
];

pub const ALLOWED_ALLERGENS: &[&str] = &[
    "gluten",
    "crustaceans",
    "eggs",
    "fish",
    "peanuts",
    "soy",
    "milk",
    "nuts",
    "celery",
    "mustard",
    "sesame",
    "sulphites",
    "lupin",
    "molluscs",
];

pub const ALLOWED_MEAL_TYPES: &[&str] = &["breakfast", "lunch", "snack", "dinner"];

pub const ALLOWED_CUISINES: &[&str] = &[
    "Spanish",
    "Catalan",
    "Italian",
    "Mexican",
    "Japanese",
    "Chinese",
    "Indian",
    "French",
    "American",
    "Mediterranean",
    "Middle Eastern",
    "Greek",
    "Thai",
    "Vietnamese",
    "Moroccan",
    "Turkish",
    "Latin American",
    "Caribbean",
    "Nordic",
    "British",
    "German",
    "Eastern European",
    "African",
    "Asian Fusion",
    "International",
];

pub struct GeminiService {
    client: reqwest::Client,
    api_key: String,
}

#[derive(Serialize)]
struct GeminiRequest {
    model: String,
    input: String,
    generation_config: GenerationConfig,
    response_format: ResponseFormat,
}

#[derive(Serialize)]
struct GenerationConfig {
    temperature: f64,
    max_output_tokens: i64,
    top_p: f64,
    thinking_level: String,
}

#[derive(Serialize)]
struct ResponseFormat {
    #[serde(rename = "type")]
    format_type: String,
    mime_type: String,
    schema: Value,
}

#[derive(Deserialize, Debug)]
struct GeminiResponse {
    steps: Option<Vec<Step>>,
}

#[derive(Deserialize, Debug)]
struct Step {
    #[serde(rename = "type")]
    step_type: String,
    content: Option<Value>,
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq)]
pub struct AuditResult {
    pub calories: Option<i32>,
    #[serde(rename = "recipeCuisine")]
    pub recipe_cuisine: Option<String>,
    #[serde(rename = "recipeYield")]
    pub recipe_yield: Option<i32>,
    #[serde(rename = "ganttTable")]
    pub gantt_table: Option<Value>,
    pub difficulty: Option<String>,
    pub protein: Option<i32>,
    pub carbohydrates: Option<i32>,
    pub fat: Option<i32>,
    #[serde(rename = "saturatedFat")]
    pub saturated_fat: Option<i32>,
    pub fiber: Option<i32>,
    pub sugar: Option<i32>,
    pub sodium: Option<i32>,
    #[serde(rename = "dietaryTags")]
    pub dietary_tags: Option<Vec<String>>,
    pub allergens: Option<Vec<String>>,
    #[serde(rename = "mealTypes")]
    pub meal_types: Option<Vec<String>>,
}

pub fn build_prompt_and_schema(recipe: &Recipe) -> (String, Value) {
    let need_calories = recipe.calories.is_none();
    let need_cuisine = recipe.recipe_cuisine.is_none();
    let need_yield = recipe.recipe_yield.is_none();
    let need_gantt = recipe.gantt_table.is_none();
    let need_difficulty = recipe.difficulty.is_none();
    let need_protein = recipe.protein.is_none();
    let need_carbs = recipe.carbohydrates.is_none();
    let need_fat = recipe.fat.is_none();
    let need_saturated_fat = recipe.saturated_fat.is_none();
    let need_fiber = recipe.fiber.is_none();
    let need_sugar = recipe.sugar.is_none();
    let need_sodium = recipe.sodium.is_none();
    let need_dietary_tags = recipe.needs_dietary_tags();
    let need_allergens = recipe.needs_allergens();
    let need_meal_types = recipe.needs_meal_types();

    let mut request_items = Vec::new();

    if need_calories {
        request_items.push(format!(
            "{}. Calories (a non-negative integer representing estimated kcal per serving).",
            request_items.len() + 1
        ));
    }

    if need_cuisine {
        request_items.push(format!(
            "{}. Recipe cuisine (must be selected from the allowed enum list).",
            request_items.len() + 1
        ));
    }

    if need_yield {
        request_items.push(format!(
            "{}. Recipe yield (a positive integer representing the estimated number of servings, e.g. 4).",
            request_items.len() + 1
        ));
    }

    if need_difficulty {
        request_items.push(format!(
            "{}. Difficulty (must be one of \"Easy\", \"Medium\", or \"Hard\" based on culinary technique complexity, active effort, and precision required: Easy = basic techniques and forgiving timing; Medium = some skill, timing/temperature coordination, or multi-stage prep; Hard = advanced techniques like tempering/emulsions/complex pastry or intricate assembly).",
            request_items.len() + 1
        ));
    }

    let need_any_macro = need_protein
        || need_carbs
        || need_fat
        || need_saturated_fat
        || need_fiber
        || need_sugar
        || need_sodium;

    if need_protein {
        request_items.push(format!(
            "{}. Protein (a non-negative integer in grams per serving).",
            request_items.len() + 1
        ));
    }

    if need_carbs {
        request_items.push(format!(
            "{}. Carbohydrates (a non-negative integer in total grams per serving).",
            request_items.len() + 1
        ));
    }

    if need_fat {
        request_items.push(format!(
            "{}. Fat (a non-negative integer in total grams per serving).",
            request_items.len() + 1
        ));
    }

    if need_saturated_fat {
        request_items.push(format!(
            "{}. Saturated fat (a non-negative integer in grams per serving; must be <= total fat).",
            request_items.len() + 1
        ));
    }

    if need_fiber {
        request_items.push(format!(
            "{}. Fiber (a non-negative integer in grams per serving; must be <= total carbohydrates).",
            request_items.len() + 1
        ));
    }

    if need_sugar {
        request_items.push(format!(
            "{}. Sugar (a non-negative integer in grams per serving; must be <= total carbohydrates).",
            request_items.len() + 1
        ));
    }

    if need_sodium {
        request_items.push(format!(
            "{}. Sodium (a non-negative integer in milligrams per serving).",
            request_items.len() + 1
        ));
    }

    if need_dietary_tags {
        request_items.push(format!(
            "{}. Dietary & lifestyle tags (array of applicable canonical tags from the allowed enum list; return [] if none apply). Apply accurately based on ingredients, cuisine, and cooking style:
- \"vegan\": no animal products at all (no meat, fish, dairy, eggs, honey).
- \"vegetarian\": no meat, poultry, fish, or seafood.
- \"pescatarian\": no land meat or poultry, includes fish/seafood.
- \"mediterranean\": aligns with traditional Mediterranean diet (olive oil, vegetables, legumes, whole grains, fish/herbs).
- \"halal\": no pork, bacon, ham, lard, gelatin, or alcohol (wine/beer/liquor).
- \"kosher\": no pork, no shellfish/crustaceans/molluscs, and no mixing meat with dairy.
- \"meal-prep\": stores, reheats, or batches well for advance weekday meals.
- \"budget-friendly\": made primarily from inexpensive, everyday staple ingredients.
- \"one-pot\": cooked entirely in a single pot, pan, sheet tray, or air fryer basket.
- \"comfort-food\": hearty, cozy, indulgent, or nostalgic homestyle dish.
- \"kid-friendly\": mild flavors and approachable textures that appeal to children.
- \"spicy\": contains noticeable chili/pepper heat (cayenne, jalapeño, chili flakes, curry paste, tabasco, etc.).",
            request_items.len() + 1
        ));
    }

    if need_allergens {
        request_items.push(format!(
            "{}. Allergens (array of EU-14 allergen IDs present in the recipe from the allowed enum list; return [] if none are present). Detect BOTH direct and implicit/composite ingredients (e.g., pesto -> nuts & milk, bechamel -> gluten & milk, mayonnaise -> eggs, soy sauce -> soy & gluten, Worcestershire sauce -> fish, wine/vinegar -> sulphites). Allowed EU-14 values:
- \"gluten\": wheat, barley, rye, regular oats, spelt, bread, pasta, couscous, regular flour, beer, regular soy sauce (ignore if explicitly gluten-free).
- \"crustaceans\": shrimp, prawns, crab, lobster, crayfish, langoustine.
- \"eggs\": eggs, yolks, whites, meringue, mayonnaise, aioli with egg.
- \"fish\": any fish, anchovies, fish sauce, Worcestershire sauce, surimi.
- \"peanuts\": peanuts, peanut butter, peanut oil.
- \"soy\": soy, tofu, tempeh, edamame, miso, soy sauce, tamari, soy milk.
- \"milk\": dairy milk, butter, cream, cheese, yogurt, ghee, whey, condensed milk (ignore plant-based milks/vegan cheeses).
- \"nuts\": tree nuts (almonds, hazelnuts, walnuts, cashews, pecans, pistachios, macadamia, pine nuts, chestnuts, marzipan, praline; NOT coconut or nutmeg).
- \"celery\": celery stalks, leaves, seeds, celeriac.
- \"mustard\": mustard seeds, mustard paste, Dijon.
- \"sesame\": sesame seeds, tahini, sesame oil, gomasio, halva.
- \"sulphites\": wine, cava, champagne, vinegar, sherry, vermouth, cider, dried apricots.
- \"lupin\": lupin beans or lupin flour.
- \"molluscs\": clams, mussels, oysters, squid, octopus, cuttlefish, scallops, cockles, snails.",
            request_items.len() + 1
        ));
    }

    if need_meal_types {
        request_items.push(format!(
            "{}. Meal planning types (array of applicable meal planning slots from the allowed enum list: \"breakfast\", \"lunch\", \"snack\", \"dinner\"; return [] for non-meal standalone components). Classify based on Mediterranean/Spanish/Catalan eating habits (recipes may be in Spanish, Catalan, or English), where lunch is often the main hearty meal and dinner can be lighter (soups, salads, omelettes, grilled fish, sandwiches):
- \"breakfast\": morning-appropriate dishes (oats, porridge, eggs, toast, pancakes, waffles, smoothies, pastries, yogurt bowls, sweet/savory morning dishes).
- \"lunch\": midday main meals (hearty stews, rice/paella, pasta, legumes, roasted meats, salads, grain bowls, savory mains).
- \"dinner\": evening meals — tag most savory mains as [\"lunch\", \"dinner\"] when they naturally fit both, and lighter evening dishes (soups, vegetable creams, salads, omelettes, grilled fish/vegetables, sandwiches/toasts) as \"dinner\" or [\"lunch\", \"dinner\"].
- \"snack\": light, portable, or small-bite items (merienda/berenar, energy balls, fruit/yogurt bowls, muffins, bars, hummus/dips, small pastries, light bites) — often alongside \"breakfast\" or \"dinner\" when appropriate.
- Return [] for non-meal items such as pure sauces, dressings, condiments, spice blends, broths/stocks, or standalone base doughs.",
            request_items.len() + 1
        ));
    }

    if need_gantt {
        request_items.push(format!(
            "{}. Gantt Table — a visual cooking-flow table organizing the recipe as a grid.
rows MUST contain an entry for EVERY ingredient in the recipe's ingredients array, maintaining the exact same order (0-indexed).
Columns represent sequential cooking actions (e.g., \"batir\", \"añadir y mezclar\", \"hornear 75 min a 180°C\").
Each action cell spans a range of ingredient rows [startRow, endRow] (INCLUSIVE, e.g. [0, 2] means rows 0, 1, and 2 participate).
Group ingredients by their first shared action step (integer group ID starting at 0).
CRITICAL FOR ACTION TEXT CONCISENESS:
- Action labels MUST be short and concise (1 to 4 words max).
- DO NOT repeat or list ingredient names in the action text! The cell rowSpan already visually links the action to its ingredients.
  * BAD: \"añadir harina, azúcares, levadura, canela y sal y volver a batir\"
  * GOOD: \"añadir y batir\" or \"mezclar y batir\"
  * BAD: \"añadir zanahoria y nueces\"
  * GOOD: \"incorporar y batir\"
- Use the exact same language as the recipe for all text (preSteps, ingredient names, action labels).
Return object structure:
- preSteps: array of preparation step strings (e.g. \"Preheat oven to 350°F\")
- rows: array of objects {{ \"ingredient\": string, \"group\": integer }}
- columns: array of objects {{ \"action\": string, \"rowSpan\": [startRow, endRow], \"colIndex\": integer }}",
            request_items.len() + 1
        ));
    }

    let items_text = request_items.join("\n");

    let mut existing_meta = Vec::new();
    if let Some(minutes) = recipe.minutes {
        existing_meta.push(format!("Total Time: {} minutes", minutes));
    }
    if let Some(method) = &recipe.method {
        existing_meta.push(format!("Cooking Method: {}", method));
    }
    if let Some(y) = recipe.recipe_yield {
        existing_meta.push(format!("Existing Servings (yield): {}", y));
    }
    if let Some(cal) = recipe.calories {
        existing_meta.push(format!("Existing Calories per serving: {} kcal", cal));
    }

    let existing_meta_section = if existing_meta.is_empty() {
        String::new()
    } else {
        let consistency_note = if need_any_macro
            && (recipe.calories.is_some() || recipe.recipe_yield.is_some())
        {
            "\nNote: Keep all per-serving nutritional estimates mathematically consistent with the existing servings and calories above (protein*4 + carbohydrates*4 + fat*9 ≈ calories, saturatedFat <= fat, sugar + fiber <= carbohydrates)."
        } else {
            ""
        };
        format!(
            "\nExisting Metadata:\n{}{}",
            existing_meta.join("\n"),
            consistency_note
        )
    };

    let prompt = format!(
        "Audit this recipe and estimate the following missing field(s):\n{}\n\nRecipe Details:\nTitle: {}\nDescription: {}\nCategories: {}{}\nIngredients:\n{}\nSteps:\n{}",
        items_text,
        recipe.title,
        recipe.description,
        recipe.categories.join(", "),
        existing_meta_section,
        recipe
            .ingredients
            .iter()
            .map(|i| format!("- {}", i))
            .collect::<Vec<_>>()
            .join("\n"),
        recipe
            .steps
            .iter()
            .enumerate()
            .map(|(idx, s)| format!("{}. {}", idx + 1, s))
            .collect::<Vec<_>>()
            .join("\n")
    );

    let mut properties = json!({});
    let mut property_ordering = Vec::new();
    let mut required = Vec::new();

    if need_calories {
        properties["calories"] = json!({ "type": "integer" });
        property_ordering.push("calories");
        required.push("calories");
    }

    if need_cuisine {
        properties["recipeCuisine"] = json!({
            "type": "string",
            "enum": ALLOWED_CUISINES
        });
        property_ordering.push("recipeCuisine");
        required.push("recipeCuisine");
    }

    if need_yield {
        properties["recipeYield"] = json!({ "type": "integer" });
        property_ordering.push("recipeYield");
        required.push("recipeYield");
    }

    if need_difficulty {
        properties["difficulty"] = json!({
            "type": "string",
            "enum": ALLOWED_DIFFICULTIES
        });
        property_ordering.push("difficulty");
        required.push("difficulty");
    }

    if need_protein {
        properties["protein"] = json!({ "type": "integer" });
        property_ordering.push("protein");
        required.push("protein");
    }

    if need_carbs {
        properties["carbohydrates"] = json!({ "type": "integer" });
        property_ordering.push("carbohydrates");
        required.push("carbohydrates");
    }

    if need_fat {
        properties["fat"] = json!({ "type": "integer" });
        property_ordering.push("fat");
        required.push("fat");
    }

    if need_saturated_fat {
        properties["saturatedFat"] = json!({ "type": "integer" });
        property_ordering.push("saturatedFat");
        required.push("saturatedFat");
    }

    if need_fiber {
        properties["fiber"] = json!({ "type": "integer" });
        property_ordering.push("fiber");
        required.push("fiber");
    }

    if need_sugar {
        properties["sugar"] = json!({ "type": "integer" });
        property_ordering.push("sugar");
        required.push("sugar");
    }

    if need_sodium {
        properties["sodium"] = json!({ "type": "integer" });
        property_ordering.push("sodium");
        required.push("sodium");
    }

    if need_dietary_tags {
        properties["dietaryTags"] = json!({
            "type": "array",
            "items": {
                "type": "string",
                "enum": ALLOWED_DIETARY_TAGS
            }
        });
        property_ordering.push("dietaryTags");
        required.push("dietaryTags");
    }

    if need_allergens {
        properties["allergens"] = json!({
            "type": "array",
            "items": {
                "type": "string",
                "enum": ALLOWED_ALLERGENS
            }
        });
        property_ordering.push("allergens");
        required.push("allergens");
    }

    if need_meal_types {
        properties["mealTypes"] = json!({
            "type": "array",
            "items": {
                "type": "string",
                "enum": ALLOWED_MEAL_TYPES
            }
        });
        property_ordering.push("mealTypes");
        required.push("mealTypes");
    }

    if need_gantt {
        properties["ganttTable"] = json!({
            "type": "object",
            "properties": {
                "preSteps": {
                    "type": "array",
                    "items": { "type": "string" }
                },
                "rows": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "ingredient": { "type": "string" },
                            "group": { "type": "integer" }
                        },
                        "required": ["ingredient", "group"]
                    }
                },
                "columns": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "action": { "type": "string" },
                            "rowSpan": {
                                "type": "array",
                                "items": { "type": "integer" },
                                "minItems": 2,
                                "maxItems": 2
                            },
                            "colIndex": { "type": "integer" }
                        },
                        "required": ["action", "rowSpan", "colIndex"]
                    }
                }
            },
            "required": ["preSteps", "rows", "columns"]
        });
        property_ordering.push("ganttTable");
        required.push("ganttTable");
    }

    let response_schema = json!({
        "type": "object",
        "properties": properties,
        "propertyOrdering": property_ordering,
        "required": required
    });

    (prompt, response_schema)
}

/// Validates that Gemini returned every requested missing field with valid values,
/// and sanitizes `dietaryTags` (filtering to allowed tags and deduplicating).
pub fn validate_and_sanitize_result(
    recipe: &Recipe,
    mut result: AuditResult,
) -> Result<AuditResult, String> {
    if recipe.calories.is_none() && result.calories.is_none() {
        return Err("Missing required field in Gemini output: calories".to_string());
    }
    if recipe.recipe_cuisine.is_none() && result.recipe_cuisine.is_none() {
        return Err("Missing required field in Gemini output: recipeCuisine".to_string());
    }
    if recipe.recipe_yield.is_none() && result.recipe_yield.is_none() {
        return Err("Missing required field in Gemini output: recipeYield".to_string());
    }
    if recipe.difficulty.is_none() && result.difficulty.is_none() {
        return Err("Missing required field in Gemini output: difficulty".to_string());
    }
    if recipe.protein.is_none() && result.protein.is_none() {
        return Err("Missing required field in Gemini output: protein".to_string());
    }
    if recipe.carbohydrates.is_none() && result.carbohydrates.is_none() {
        return Err("Missing required field in Gemini output: carbohydrates".to_string());
    }
    if recipe.fat.is_none() && result.fat.is_none() {
        return Err("Missing required field in Gemini output: fat".to_string());
    }
    if recipe.saturated_fat.is_none() && result.saturated_fat.is_none() {
        return Err("Missing required field in Gemini output: saturatedFat".to_string());
    }
    if recipe.fiber.is_none() && result.fiber.is_none() {
        return Err("Missing required field in Gemini output: fiber".to_string());
    }
    if recipe.sugar.is_none() && result.sugar.is_none() {
        return Err("Missing required field in Gemini output: sugar".to_string());
    }
    if recipe.sodium.is_none() && result.sodium.is_none() {
        return Err("Missing required field in Gemini output: sodium".to_string());
    }
    if recipe.needs_dietary_tags() && result.dietary_tags.is_none() {
        return Err("Missing required field in Gemini output: dietaryTags".to_string());
    }
    if recipe.needs_allergens() && result.allergens.is_none() {
        return Err("Missing required field in Gemini output: allergens".to_string());
    }
    if recipe.needs_meal_types() && result.meal_types.is_none() {
        return Err("Missing required field in Gemini output: mealTypes".to_string());
    }
    if recipe.gantt_table.is_none() && result.gantt_table.is_none() {
        return Err("Missing required field in Gemini output: ganttTable".to_string());
    }

    if let Some(ref cuisine) = result.recipe_cuisine {
        if !ALLOWED_CUISINES.contains(&cuisine.as_str()) {
            return Err(format!("Invalid recipeCuisine value: {}", cuisine));
        }
    }

    if let Some(ref difficulty) = result.difficulty {
        if !ALLOWED_DIFFICULTIES.contains(&difficulty.as_str()) {
            return Err(format!("Invalid difficulty value: {}", difficulty));
        }
    }

    if let Some(y) = result.recipe_yield {
        if y <= 0 {
            return Err(format!("Invalid non-positive recipeYield value: {}", y));
        }
    }

    for (name, val) in [
        ("calories", result.calories),
        ("protein", result.protein),
        ("carbohydrates", result.carbohydrates),
        ("fat", result.fat),
        ("saturatedFat", result.saturated_fat),
        ("fiber", result.fiber),
        ("sugar", result.sugar),
        ("sodium", result.sodium),
    ] {
        if let Some(v) = val {
            if v < 0 {
                return Err(format!("Invalid negative {} value: {}", name, v));
            }
        }
    }

    if let Some(tags) = result.dietary_tags.take() {
        let mut seen = HashSet::new();
        let sanitized: Vec<String> = tags
            .into_iter()
            .filter(|tag| ALLOWED_DIETARY_TAGS.contains(&tag.as_str()))
            .filter(|tag| seen.insert(tag.clone()))
            .collect();
        result.dietary_tags = Some(sanitized);
    }

    if let Some(allergens) = result.allergens.take() {
        let mut seen = HashSet::new();
        let sanitized: Vec<String> = allergens
            .into_iter()
            .filter(|a| ALLOWED_ALLERGENS.contains(&a.as_str()))
            .filter(|a| seen.insert(a.clone()))
            .collect();
        result.allergens = Some(sanitized);
    }

    if let Some(meal_types) = result.meal_types.take() {
        let mut seen = HashSet::new();
        let sanitized: Vec<String> = meal_types
            .into_iter()
            .filter(|m| ALLOWED_MEAL_TYPES.contains(&m.as_str()))
            .filter(|m| seen.insert(m.clone()))
            .collect();
        result.meal_types = Some(sanitized);
    }

    Ok(result)
}

impl GeminiService {
    pub fn new(api_key: String) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()
            .unwrap_or_default();

        Self { api_key, client }
    }

    /// Calls the Gemini Interactions API to audit a recipe and extract missing metadata.
    pub async fn audit_recipe(&self, recipe: &Recipe) -> Result<AuditResult, GeminiError> {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/interactions?key={}",
            self.api_key
        );

        let (prompt, response_schema) = build_prompt_and_schema(recipe);

        let payload = GeminiRequest {
            model: "models/gemini-3.5-flash-lite".to_string(),
            input: prompt,
            generation_config: GenerationConfig {
                temperature: 1.0,
                max_output_tokens: 65536,
                top_p: 0.95,
                thinking_level: "minimal".to_string(),
            },
            response_format: ResponseFormat {
                format_type: "text".to_string(),
                mime_type: "application/json".to_string(),
                schema: response_schema,
            },
        };

        let response = self
            .client
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| GeminiError::Other(format!("HTTP request error: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let retry_after_header = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| parse_retry_after_header(s, Utc::now()));
            let error_body = response.text().await.unwrap_or_default();
            let message = format!("Gemini API error ({}): {}", status, error_body);

            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let retry_after_body = parse_retry_after_from_body(&error_body);
                let retry_after = match (retry_after_header, retry_after_body) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                return Err(GeminiError::RateLimited {
                    retry_after,
                    message,
                });
            }

            return Err(GeminiError::Other(message));
        }

        let gemini_resp: GeminiResponse = response.json().await.map_err(|e| {
            GeminiError::Other(format!("Failed to parse Gemini response JSON: {}", e))
        })?;

        let steps = gemini_resp
            .steps
            .ok_or_else(|| GeminiError::Other("No steps found in Gemini response".to_string()))?;

        let text_content = extract_text_from_steps(&steps).ok_or_else(|| {
            GeminiError::Other(
                "Could not find model output text in Gemini interaction steps".to_string(),
            )
        })?;

        let raw_result: AuditResult = serde_json::from_str(&text_content).map_err(|e| {
            GeminiError::Other(format!(
                "Failed to deserialize model output JSON schema: {}. Raw text: {}",
                e, text_content
            ))
        })?;

        validate_and_sanitize_result(recipe, raw_result).map_err(GeminiError::Other)
    }
}

fn extract_text_from_steps(steps: &[Step]) -> Option<String> {
    for step in steps {
        if step.step_type == "model_output" {
            if let Some(content_val) = &step.content {
                if let Some(arr) = content_val.as_array() {
                    for part in arr {
                        if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                            return Some(text.to_string());
                        }
                    }
                } else if let Some(text) = content_val.as_str() {
                    return Some(text.to_string());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::oid::ObjectId;
    use serde_json::json;

    fn make_full_recipe() -> Recipe {
        Recipe {
            id: ObjectId::new(),
            title: "Paella".to_string(),
            description: "Traditional Spanish dish".to_string(),
            categories: vec!["Rice".to_string()],
            ingredients: vec!["Rice".to_string(), "Saffron".to_string()],
            steps: vec!["Cook rice".to_string()],
            minutes: Some(45),
            method: Some("Frying pan".to_string()),
            calories: Some(600),
            recipe_cuisine: Some("Spanish".to_string()),
            recipe_yield: Some(4),
            gantt_table: Some(json!({})),
            difficulty: Some("Medium".to_string()),
            protein: Some(25),
            carbohydrates: Some(70),
            fat: Some(18),
            saturated_fat: Some(4),
            fiber: Some(3),
            sugar: Some(2),
            sodium: Some(750),
            dietary_tags: Some(vec!["mediterranean".to_string()]),
            allergens: Some(vec!["crustaceans".to_string()]),
            meal_types: Some(vec!["lunch".to_string()]),
        }
    }

    #[test]
    fn test_extract_text_from_steps_array() {
        let steps = vec![
            Step {
                step_type: "thought".to_string(),
                content: Some(json!("Thinking process...")),
            },
            Step {
                step_type: "model_output".to_string(),
                content: Some(json!([
                    {
                        "type": "text",
                        "text": "{\"calories\": 350, \"recipeCuisine\": \"Italian\", \"recipeYield\": 4}"
                    }
                ])),
            },
        ];

        let text = extract_text_from_steps(&steps);
        assert_eq!(
            text,
            Some(
                "{\"calories\": 350, \"recipeCuisine\": \"Italian\", \"recipeYield\": 4}"
                    .to_string()
            )
        );
    }

    #[test]
    fn test_extract_text_from_steps_string() {
        let steps = vec![Step {
            step_type: "model_output".to_string(),
            content: Some(json!(
                "{\"calories\": 450, \"recipeCuisine\": \"Mexican\", \"recipeYield\": 6}"
            )),
        }];

        let text = extract_text_from_steps(&steps);
        assert_eq!(
            text,
            Some(
                "{\"calories\": 450, \"recipeCuisine\": \"Mexican\", \"recipeYield\": 6}"
                    .to_string()
            )
        );
    }

    #[test]
    fn test_audit_result_deserialization_with_new_fields() {
        let raw_json = r#"{
            "difficulty": "Easy",
            "protein": 24,
            "carbohydrates": 40,
            "fat": 12,
            "saturatedFat": 3,
            "fiber": 6,
            "sugar": 4,
            "sodium": 480,
            "dietaryTags": ["mediterranean", "one-pot"],
            "allergens": ["gluten", "milk"],
            "mealTypes": ["lunch", "dinner"]
        }"#;
        let result: AuditResult = serde_json::from_str(raw_json).unwrap();
        assert_eq!(result.difficulty, Some("Easy".to_string()));
        assert_eq!(result.protein, Some(24));
        assert_eq!(result.carbohydrates, Some(40));
        assert_eq!(result.fat, Some(12));
        assert_eq!(result.saturated_fat, Some(3));
        assert_eq!(result.fiber, Some(6));
        assert_eq!(result.sugar, Some(4));
        assert_eq!(result.sodium, Some(480));
        assert_eq!(
            result.dietary_tags,
            Some(vec!["mediterranean".to_string(), "one-pot".to_string()])
        );
        assert_eq!(
            result.allergens,
            Some(vec!["gluten".to_string(), "milk".to_string()])
        );
        assert_eq!(
            result.meal_types,
            Some(vec!["lunch".to_string(), "dinner".to_string()])
        );
        assert_eq!(result.calories, None);
        assert_eq!(result.gantt_table, None);
    }

    #[test]
    fn test_build_prompt_and_schema_single_missing_field() {
        let mut recipe = make_full_recipe();
        recipe.recipe_cuisine = None;

        let (prompt, schema) = build_prompt_and_schema(&recipe);
        assert!(prompt.contains("1. Recipe cuisine (must be selected from the allowed enum list)."));
        assert!(!prompt.contains("1. Calories"));
        assert!(!prompt.contains("Difficulty"));
        assert!(!prompt.contains("Gantt Table"));

        let req_array = schema["required"].as_array().unwrap();
        assert_eq!(req_array.len(), 1);
        assert_eq!(req_array[0], "recipeCuisine");
        assert!(schema["properties"].get("calories").is_none());
        assert!(schema["properties"].get("recipeCuisine").is_some());
    }

    #[test]
    fn test_build_prompt_and_schema_partial_reaudit_existing_recipes() {
        // Simulates one of the 600+ existing recipes that already has v1 fields
        let recipe = Recipe {
            id: ObjectId::new(),
            title: "Paella".to_string(),
            description: "Traditional Spanish dish".to_string(),
            categories: vec!["Rice".to_string()],
            ingredients: vec!["Rice".to_string(), "Saffron".to_string()],
            steps: vec!["Cook rice".to_string()],
            minutes: Some(50),
            method: Some("Frying pan".to_string()),
            calories: Some(600),
            recipe_cuisine: Some("Spanish".to_string()),
            recipe_yield: Some(4),
            gantt_table: Some(json!({"preSteps": [], "rows": [], "columns": []})),
            difficulty: None,
            protein: None,
            carbohydrates: None,
            fat: None,
            saturated_fat: None,
            fiber: None,
            sugar: None,
            sodium: None,
            dietary_tags: None,
            allergens: None,
            meal_types: None,
        };

        let (prompt, schema) = build_prompt_and_schema(&recipe);
        // Should include existing metadata context for macro & difficulty consistency
        assert!(prompt.contains("Total Time: 50 minutes"));
        assert!(prompt.contains("Cooking Method: Frying pan"));
        assert!(prompt.contains("Existing Servings (yield): 4"));
        assert!(prompt.contains("Existing Calories per serving: 600 kcal"));
        assert!(prompt.contains("mathematically consistent"));

        // Should NOT re-request already populated fields
        assert!(schema["properties"].get("calories").is_none());
        assert!(schema["properties"].get("recipeCuisine").is_none());
        assert!(schema["properties"].get("recipeYield").is_none());
        assert!(schema["properties"].get("ganttTable").is_none());

        // Should request all 11 new fields
        let req_array = schema["required"].as_array().unwrap();
        assert_eq!(req_array.len(), 11);
        for key in [
            "difficulty",
            "protein",
            "carbohydrates",
            "fat",
            "saturatedFat",
            "fiber",
            "sugar",
            "sodium",
            "dietaryTags",
            "allergens",
            "mealTypes",
        ] {
            assert!(
                schema["properties"].get(key).is_some(),
                "Expected schema property: {}",
                key
            );
        }
    }

    #[test]
    fn test_build_prompt_and_schema_all_missing_fields() {
        let recipe = Recipe {
            id: ObjectId::new(),
            title: "Tacos".to_string(),
            description: "Tasty tacos".to_string(),
            categories: vec![],
            ingredients: vec!["Tortilla".to_string()],
            steps: vec!["Assemble".to_string()],
            minutes: Some(15),
            method: Some("Frying pan".to_string()),
            calories: None,
            recipe_cuisine: None,
            recipe_yield: None,
            gantt_table: None,
            difficulty: None,
            protein: None,
            carbohydrates: None,
            fat: None,
            saturated_fat: None,
            fiber: None,
            sugar: None,
            sodium: None,
            dietary_tags: Some(vec![]), // simulates Prisma default on newly created recipe
            allergens: Some(vec![]),    // simulates Prisma default on newly created recipe
            meal_types: Some(vec![]),   // simulates Prisma default on newly created recipe
        };

        let (_prompt, schema) = build_prompt_and_schema(&recipe);
        let req_array = schema["required"].as_array().unwrap();
        assert_eq!(req_array.len(), 15);
    }

    #[test]
    fn test_build_prompt_and_schema_meal_types_only_backfill() {
        let mut recipe = make_full_recipe();
        recipe.meal_types = None;

        let (prompt, schema) = build_prompt_and_schema(&recipe);
        assert!(prompt.contains("Meal planning types"));
        assert!(prompt.contains("Mediterranean/Spanish/Catalan"));
        let req_array = schema["required"].as_array().unwrap();
        assert_eq!(req_array.len(), 1);
        assert_eq!(req_array[0], "mealTypes");
        assert_eq!(
            schema["properties"]["mealTypes"]["items"]["enum"],
            json!(ALLOWED_MEAL_TYPES)
        );
    }

    #[test]
    fn test_validate_and_sanitize_result_success_and_dedup() {
        let mut recipe = make_full_recipe();
        recipe.difficulty = None;
        recipe.dietary_tags = None;
        recipe.allergens = None;
        recipe.meal_types = None;

        let raw = AuditResult {
            difficulty: Some("Easy".to_string()),
            dietary_tags: Some(vec![
                "vegan".to_string(),
                "one-pot".to_string(),
                "vegan".to_string(),
                "invented-tag".to_string(),
            ]),
            allergens: Some(vec![
                "gluten".to_string(),
                "soy".to_string(),
                "gluten".to_string(),
                "not-an-allergen".to_string(),
            ]),
            meal_types: Some(vec![
                "breakfast".to_string(),
                "snack".to_string(),
                "breakfast".to_string(),
                "brunch".to_string(),
            ]),
            ..Default::default()
        };

        let validated = validate_and_sanitize_result(&recipe, raw).unwrap();
        assert_eq!(validated.difficulty, Some("Easy".to_string()));
        assert_eq!(
            validated.dietary_tags,
            Some(vec!["vegan".to_string(), "one-pot".to_string()])
        );
        assert_eq!(
            validated.allergens,
            Some(vec!["gluten".to_string(), "soy".to_string()])
        );
        assert_eq!(
            validated.meal_types,
            Some(vec!["breakfast".to_string(), "snack".to_string()])
        );
    }

    #[test]
    fn test_validate_and_sanitize_result_allows_empty_meal_types_and_rejects_missing() {
        let mut recipe = make_full_recipe();
        recipe.meal_types = None;

        // Empty array is valid for sauces/condiments
        let sauce_result = AuditResult {
            meal_types: Some(vec![]),
            ..Default::default()
        };
        let validated = validate_and_sanitize_result(&recipe, sauce_result).unwrap();
        assert_eq!(validated.meal_types, Some(vec![]));

        // Missing mealTypes when requested should fail
        let missing = AuditResult::default();
        assert!(validate_and_sanitize_result(&recipe, missing).is_err());
    }

    #[test]
    fn test_validate_and_sanitize_result_rejects_missing_or_invalid() {
        let mut recipe = make_full_recipe();
        recipe.difficulty = None;
        recipe.protein = None;

        // Missing protein
        let missing = AuditResult {
            difficulty: Some("Easy".to_string()),
            protein: None,
            ..Default::default()
        };
        assert!(validate_and_sanitize_result(&recipe, missing).is_err());

        // Invalid difficulty enum
        let invalid_diff = AuditResult {
            difficulty: Some("Impossible".to_string()),
            protein: Some(20),
            ..Default::default()
        };
        assert!(validate_and_sanitize_result(&recipe, invalid_diff).is_err());

        // Negative macro
        let negative = AuditResult {
            difficulty: Some("Easy".to_string()),
            protein: Some(-5),
            ..Default::default()
        };
        assert!(validate_and_sanitize_result(&recipe, negative).is_err());
    }

    #[test]
    fn test_parse_duration_prefix_variants() {
        assert_eq!(
            parse_duration_prefix("15h9m56s or upgrade your tier"),
            Some(Duration::from_secs(15 * 3600 + 9 * 60 + 56))
        );
        assert_eq!(
            parse_duration_prefix("15h 9m 56s."),
            Some(Duration::from_secs(15 * 3600 + 9 * 60 + 56))
        );
        assert_eq!(
            parse_duration_prefix("54596.2s"),
            Some(Duration::from_secs(54597))
        );
        assert_eq!(
            parse_duration_prefix("1d2h3m4s"),
            Some(Duration::from_secs(86400 + 2 * 3600 + 3 * 60 + 4))
        );
        assert_eq!(parse_duration_prefix("42s"), Some(Duration::from_secs(42)));
        assert_eq!(parse_duration_prefix("500ms"), Some(Duration::from_secs(1)));
        assert_eq!(parse_duration_prefix("0s"), None);
        assert_eq!(parse_duration_prefix("later"), None);
        assert_eq!(parse_duration_prefix("12345"), None);
    }

    #[test]
    fn test_parse_retry_after_from_body_daily_quota_message() {
        let body = r#"{"error":{"message":"Rate limit exceeded for model gemini-3.5-flash-lite (limit: 500 requests per day on Free Tier). Please retry in 15h9m56s or upgrade your tier at https://aistudio.google.com/rate-limit.","code":"too_many_requests"}}"#;
        assert_eq!(
            parse_retry_after_from_body(body),
            Some(Duration::from_secs(15 * 3600 + 9 * 60 + 56))
        );
    }

    #[test]
    fn test_parse_retry_after_from_body_rpc_retry_delay() {
        let body = r#"{"error":{"code":429,"message":"Resource exhausted","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"54596s"}]}}"#;
        assert_eq!(
            parse_retry_after_from_body(body),
            Some(Duration::from_secs(54596))
        );
    }

    #[test]
    fn test_parse_retry_after_from_body_no_hint() {
        let body = r#"{"error":{"message":"Too many requests","code":"too_many_requests"}}"#;
        assert_eq!(parse_retry_after_from_body(body), None);
    }

    #[test]
    fn test_parse_retry_after_header_seconds_and_http_date() {
        let now = DateTime::parse_from_rfc3339("2026-12-14T16:50:00Z")
            .unwrap()
            .with_timezone(&Utc);

        assert_eq!(
            parse_retry_after_header("3600", now),
            Some(Duration::from_secs(3600))
        );
        assert_eq!(parse_retry_after_header("0", now), None);
        assert_eq!(
            parse_retry_after_header("Tue, 15 Dec 2026 08:00:00 GMT", now),
            Some(Duration::from_secs(15 * 3600 + 10 * 60))
        );
        // Past HTTP date returns None
        assert_eq!(
            parse_retry_after_header("Mon, 14 Dec 2026 15:00:00 GMT", now),
            None
        );
    }

    #[test]
    fn test_compute_rate_limit_wait_with_hint_and_fallback() {
        // With parsed retry_after, adds safety buffer
        let hinted = compute_rate_limit_wait(
            Some(Duration::from_secs(15 * 3600 + 9 * 60 + 56)),
            24,
            RATE_LIMIT_BUFFER_SECS,
        );
        assert_eq!(hinted, Duration::from_secs(15 * 3600 + 10 * 60 + 56));

        // Without retry_after, falls back to next day (24h)
        let fallback = compute_rate_limit_wait(None, 24, RATE_LIMIT_BUFFER_SECS);
        assert_eq!(fallback, Duration::from_secs(24 * 3600));

        // Zero duration also falls back to next day
        let zero_fallback =
            compute_rate_limit_wait(Some(Duration::ZERO), 24, RATE_LIMIT_BUFFER_SECS);
        assert_eq!(zero_fallback, Duration::from_secs(24 * 3600));
    }

    #[test]
    fn test_format_duration() {
        assert_eq!(
            format_duration(Duration::from_secs(15 * 3600 + 10 * 60 + 56)),
            "15h 10m 56s"
        );
        assert_eq!(format_duration(Duration::from_secs(24 * 3600)), "24h 0m 0s");
        assert_eq!(format_duration(Duration::from_secs(95)), "1m 35s");
        assert_eq!(format_duration(Duration::from_secs(45)), "45s");
    }
}
