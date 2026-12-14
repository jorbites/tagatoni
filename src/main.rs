mod logging;
mod model;
mod service;

use chrono::Utc;
use dotenv::dotenv;
use mongodb::{bson::oid::ObjectId, options::ClientOptions, Client};
use service::gemini::{
    compute_rate_limit_wait, format_duration, GeminiError, GeminiService,
    DEFAULT_RATE_LIMIT_FALLBACK_HOURS, RATE_LIMIT_BUFFER_SECS,
};
use service::mailer::MailerService;
use service::mongo::MongoService;
use service::turso::TursoService;
use std::env;
use std::time::Duration;
use tracing::{debug, error, info, warn};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenv().ok();

    logging::init_logging("tagatoni");

    info!("Starting Tagatoni Recipe Audit Agent 🏷️");

    let mongodb_uri = env::var("MONGODB_URI").expect("MONGODB_URI must be set");
    let db_name = env::var("DB_NAME").unwrap_or_else(|_| "jorbites".to_string());
    let gemini_api_key = env::var("GEMINI_API_KEY").expect("GEMINI_API_KEY must be set");
    let turso_url = env::var("TURSO_URL").expect("TURSO_URL must be set");
    let turso_token = env::var("TURSO_AUTH_TOKEN").expect("TURSO_AUTH_TOKEN must be set");

    let sleep_between_recipes_secs = env::var("SLEEP_BETWEEN_RECIPES_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(60);

    let idle_sleep_secs = env::var("IDLE_SLEEP_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(600);

    let max_retries = env::var("MAX_RETRIES")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(3);

    let retry_cooldown_hours = env::var("RETRY_COOLDOWN_HOURS")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(24);

    let rate_limit_fallback_sleep_hours = env::var("RATE_LIMIT_FALLBACK_SLEEP_HOURS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_RATE_LIMIT_FALLBACK_HOURS);

    info!("Connecting to MongoDB...");
    let mongo_options = ClientOptions::parse(&mongodb_uri).await?;
    let mongo_client = Client::with_options(mongo_options)?;
    let mongo_service = MongoService::new(mongo_client, db_name);

    info!("Connecting to Turso...");
    let turso_service = TursoService::new(&turso_url, &turso_token).await?;

    let gemini_service = GeminiService::new(gemini_api_key);
    let mailer_service = MailerService::from_env();

    info!("Services initialized. Starting audit loop.");

    loop {
        // 1. Fetch blocked error recipe IDs from Turso so MongoDB skips them in $nin
        let excluded_oids: Vec<ObjectId> = match turso_service
            .get_blocked_error_recipe_ids(max_retries, retry_cooldown_hours)
            .await
        {
            Ok(ids) => ids
                .into_iter()
                .filter_map(|id| ObjectId::parse_str(&id).ok())
                .collect(),
            Err(e) => {
                error!(
                    "Error fetching blocked error IDs from Turso: {}. Retrying in 10s...",
                    e
                );
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            }
        };

        // 2. Fetch next recipe to audit
        let fetch_result = mongo_service
            .fetch_next_recipe_to_audit(&excluded_oids)
            .await;
        let recipe = match fetch_result {
            Ok(Some(r)) => r,
            Ok(None) => {
                info!(
                    "No recipes to audit. Sleeping for {} seconds...",
                    idle_sleep_secs
                );
                tokio::time::sleep(Duration::from_secs(idle_sleep_secs)).await;
                continue;
            }
            Err(e) => {
                error!(
                    "Error fetching recipe from MongoDB: {}. Retrying in 10s...",
                    e
                );
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            }
        };

        let recipe_id_str = recipe.id.to_hex();
        let recipe_title = recipe.title.clone();

        // 3. Check Turso to see if it needs processing
        match turso_service
            .needs_processing(&recipe_id_str, max_retries, retry_cooldown_hours)
            .await
        {
            Ok(true) => {
                info!("Processing recipe: {} ({})", recipe_title, recipe_id_str);
            }
            Ok(false) => {
                // If it is not ready for processing (already ok/skipped, or cooldown active),
                // we skip it. Sleep a tiny bit (2 seconds) to avoid CPU thrashing if MongoDB keeps returning it.
                debug!(
                    "Recipe {} ({}) does not need processing. Skipping.",
                    recipe_title, recipe_id_str
                );
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            Err(e) => {
                error!("Error querying Turso database: {}. Retrying in 10s...", e);
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            }
        }

        // 4. Double check if all fields are non-null in MongoDB
        if recipe.is_fully_audited() {
            info!(
                "Recipe {} ({}) already has all fields populated in MongoDB. Marking as skipped.",
                recipe_title, recipe_id_str
            );
            if let Err(e) = turso_service.mark_skipped(&recipe_id_str).await {
                error!(
                    "Failed to mark recipe {} as skipped in Turso: {}",
                    recipe_id_str, e
                );
            }
            continue;
        }

        // 5. Call Gemini Interactions API with exponential backoff for transient errors.
        // On HTTP 429 (rate limit / daily quota exceeded), pause the whole loop until the
        // quota resets instead of retrying immediately, marking recipes as errored, or
        // sending per-recipe error alerts.
        let mut gemini_result = None;
        let mut rate_limit_wait: Option<Duration> = None;
        let mut last_error = String::new();
        let mut backoff_secs = 5;
        for attempt in 1..=3 {
            match gemini_service.audit_recipe(&recipe).await {
                Ok(res) => {
                    gemini_result = Some(res);
                    break;
                }
                Err(GeminiError::RateLimited {
                    retry_after,
                    message,
                }) => {
                    let wait = compute_rate_limit_wait(
                        retry_after,
                        rate_limit_fallback_sleep_hours,
                        RATE_LIMIT_BUFFER_SECS,
                    );
                    warn!(
                        "Gemini API rate limit (429) hit while processing recipe {} ({}): {}.",
                        recipe_title, recipe_id_str, message
                    );
                    rate_limit_wait = Some(wait);
                    break;
                }
                Err(GeminiError::Other(e)) => {
                    last_error = e.clone();
                    warn!(
                        "Gemini API attempt {} failed for recipe {}: {}.",
                        attempt, recipe_id_str, e
                    );
                    if attempt < 3 {
                        info!("Backing off for {} seconds before retry...", backoff_secs);
                        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                        backoff_secs *= 2;
                    }
                }
            }
        }

        if let Some(wait) = rate_limit_wait {
            let resume_at = Utc::now()
                + chrono::Duration::from_std(wait).unwrap_or_else(|_| chrono::Duration::hours(24));
            info!(
                "Pausing audit loop for {} (resuming around {}) due to Gemini API rate limit. Recipe {} will not be marked as error.",
                format_duration(wait),
                resume_at.to_rfc3339(),
                recipe_id_str
            );
            tokio::time::sleep(wait).await;
            continue;
        }

        let audit_result = match gemini_result {
            Some(res) => res,
            None => {
                let err_msg = format!(
                    "Gemini API call failed after 3 attempts with exponential backoff: {}",
                    last_error
                );
                error!("{}, marking recipe {} as error.", err_msg, recipe_id_str);

                if let Err(e) = turso_service.mark_error(&recipe_id_str, &err_msg).await {
                    error!("Failed to record error in Turso: {}", e);
                }

                let _ = mailer_service
                    .send_error_alert(&recipe_id_str, &recipe_title, &err_msg, max_retries)
                    .await;

                tokio::time::sleep(Duration::from_secs(sleep_between_recipes_secs)).await;
                continue;
            }
        };

        // 6. Update MongoDB
        info!(
            "Audit successful for recipe {}: Calories = {:?}, Cuisine = {:?}, Yield = {:?}, Difficulty = {:?}, Protein = {:?}g, Carbs = {:?}g, Fat = {:?}g, SatFat = {:?}g, Fiber = {:?}g, Sugar = {:?}g, Sodium = {:?}mg, DietaryTags = {:?}, Allergens = {:?}, MealTypes = {:?}, GanttTable = {}. Updating MongoDB...",
            recipe_title,
            audit_result.calories,
            audit_result.recipe_cuisine,
            audit_result.recipe_yield,
            audit_result.difficulty,
            audit_result.protein,
            audit_result.carbohydrates,
            audit_result.fat,
            audit_result.saturated_fat,
            audit_result.fiber,
            audit_result.sugar,
            audit_result.sodium,
            audit_result.dietary_tags,
            audit_result.allergens,
            audit_result.meal_types,
            if audit_result.gantt_table.is_some() { "Present" } else { "None" }
        );
        match mongo_service
            .update_recipe_seo(&recipe.id, &audit_result)
            .await
        {
            Ok(_) => {
                info!("MongoDB updated successfully for recipe {}.", recipe_title);
                if let Err(e) = turso_service.mark_ok(&recipe_id_str).await {
                    error!(
                        "Failed to mark recipe {} as OK in Turso: {}",
                        recipe_id_str, e
                    );
                }
            }
            Err(e) => {
                let err_msg = format!("Failed to update recipe in MongoDB: {}", e);
                error!("{}", err_msg);
                if let Err(te) = turso_service.mark_error(&recipe_id_str, &err_msg).await {
                    error!("Failed to record MongoDB update error in Turso: {}", te);
                }
                let _ = mailer_service
                    .send_error_alert(&recipe_id_str, &recipe_title, &err_msg, 1)
                    .await;
            }
        }

        // 7. Sleep between recipes
        info!(
            "Sleeping for {} seconds before the next recipe...",
            sleep_between_recipes_secs
        );
        tokio::time::sleep(Duration::from_secs(sleep_between_recipes_secs)).await;
    }
}
