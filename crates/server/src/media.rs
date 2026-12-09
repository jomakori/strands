// Note media: stores and fetches a note's original uploaded bytes.

use sqlx::PgPool;
use uuid::Uuid;

use crate::error::AppError;

/// Stores or replaces a note's original media bytes.
pub async fn put(
    pool: &PgPool,
    note_id: Uuid,
    user_id: Uuid,
    content_type: &str,
    bytes: &[u8],
    width: i32,
    height: i32,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO note_media (note_id, user_id, content_type, byte_size, bytes, width, height) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (note_id) DO UPDATE SET \
         content_type = EXCLUDED.content_type, byte_size = EXCLUDED.byte_size, \
         bytes = EXCLUDED.bytes, width = EXCLUDED.width, height = EXCLUDED.height",
    )
    .bind(note_id)
    .bind(user_id)
    .bind(content_type)
    .bind(bytes.len() as i64)
    .bind(bytes)
    .bind(width)
    .bind(height)
    .execute(pool)
    .await?;

    Ok(())
}

/// Fetches a note's original media content type and bytes, if present.
pub async fn get(
    pool: &PgPool,
    note_id: Uuid,
    user_id: Uuid,
) -> Result<Option<(String, Vec<u8>)>, AppError> {
    let row = sqlx::query_as::<_, (String, Vec<u8>)>(
        "SELECT content_type, bytes FROM note_media WHERE note_id = $1 AND user_id = $2",
    )
    .bind(note_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;

    Ok(row)
}
