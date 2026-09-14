use axum::{
    extract::Request,
    http::{StatusCode, header},
    middleware::Next,
    response::Response,
};
use jsonwebtoken::{decode, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use crate::config::get_config;
use uuid::Uuid;
use crate::entities::user;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthUser {
    pub id: Uuid,
    pub username: String,
    pub role: user::Role,
}

#[derive(Serialize, Deserialize)]
struct Claims {
    sub: String,
    exp: usize,
    role: user::Role,
    user_id: Uuid,
}

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use sha2::{Digest, Sha256};
use crate::entities::api_key::{self, Entity as ApiKey};
use crate::entities::project::Entity as Project;
use crate::error::AppError;
use crate::middleware::api_key::ProjectContext;
use crate::models::settings::ProjectSettings;

#[derive(Debug, Clone)]
pub enum AuthSession {
    User(AuthUser),
    ApiKey(ProjectContext),
}

pub async fn dual_auth_middleware(
    axum::extract::State(db): axum::extract::State<DatabaseConnection>,
    headers: axum::http::HeaderMap,
    mut req: Request,
    next: Next,
) -> Result<Response, AppError> {
    let method = req.method().to_string();
    let uri = req.uri().to_string();

    // 1. Check for API key (header: x-api-key, or query param: api_key / key)
    let raw_api_key = if let Some(header_val) = headers.get("x-api-key").and_then(|h| h.to_str().ok()) {
        Some(header_val.to_string())
    } else if let Some(query_str) = req.uri().query() {
        query_str.split('&').find_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            let key = parts.next()?;
            let value = parts.next()?;
            if key == "api_key" || key == "key" {
                Some(value.to_string())
            } else {
                None
            }
        })
    } else {
        None
    };

    if let Some(key_str) = raw_api_key {
        let mut hasher = Sha256::new();
        hasher.update(key_str.as_bytes());
        let key_hash = format!("{:x}", hasher.finalize());

        let result = ApiKey::find()
            .filter(api_key::Column::KeyHash.eq(&key_hash))
            .find_also_related(Project)
            .one(&db)
            .await
            .map_err(AppError::DatabaseError)?;

        if let Some((api_key, project)) = result {
            let project = match project {
                Some(p) => p,
                None => {
                    println!("DualAuth | {} {} | res=500 | Orphaned API Key", method, uri);
                    return Err(AppError::InternalServerError("Orphaned API Key".to_string()));
                }
            };

            if project.deleted_at.is_some() {
                println!("DualAuth | {} {} | project={} | res=403 | Project deleted", method, uri, project.name);
                return Err(AppError::Forbidden("Project has been deleted".to_string()));
            }

            if !api_key.is_active {
                println!("DualAuth | {} {} | project={} | res=401 | API Key is inactive", method, uri, project.name);
                return Err(AppError::Unauthorized("API Key is inactive".to_string()));
            }

            if let Some(expires_at) = api_key.expires_at {
                if expires_at < chrono::Utc::now().naive_utc() {
                    println!("DualAuth | {} {} | project={} | res=401 | API Key has expired", method, uri, project.name);
                    return Err(AppError::Unauthorized("API Key has expired".to_string()));
                }
            }

            let settings: ProjectSettings = serde_json::from_value(project.settings.clone())
                .unwrap_or_default();

            let project_ctx = ProjectContext {
                id: project.id,
                name: project.name,
                settings,
            };

            req.extensions_mut().insert(project_ctx.clone());
            req.extensions_mut().insert(AuthSession::ApiKey(project_ctx));

            return Ok(next.run(req).await);
        } else {
            println!("DualAuth | {} {} | res=401 | Invalid API Key", method, uri);
            return Err(AppError::Unauthorized("Invalid API Key".to_string()));
        }
    }

    // 2. Check for User JWT (header: Authorization: Bearer <jwt>, or query: ?token=)
    let auth_header = headers.get(header::AUTHORIZATION).and_then(|h| h.to_str().ok());
    let jwt_token = if let Some(auth) = auth_header {
        if auth.starts_with("Bearer ") {
            Some(auth[7..].to_string())
        } else {
            None
        }
    } else if let Some(query_str) = req.uri().query() {
        query_str.split('&').find_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            let key = parts.next()?;
            let value = parts.next()?;
            if key == "token" {
                Some(value.to_string())
            } else {
                None
            }
        })
    } else {
        None
    };

    if let Some(token) = jwt_token {
        let token_data = decode::<Claims>(
            &token,
            &DecodingKey::from_secret(get_config().jwt_secret.as_ref()),
            &Validation::default(),
        )
        .map_err(|e| {
            eprintln!("JWT decode error: {}", e);
            AppError::Unauthorized("Invalid or expired session token".to_string())
        })?;

        let auth_user = AuthUser {
            id: token_data.claims.user_id,
            username: token_data.claims.sub,
            role: token_data.claims.role,
        };

        req.extensions_mut().insert(auth_user.clone());
        req.extensions_mut().insert(AuthSession::User(auth_user));

        return Ok(next.run(req).await);
    }

    println!("DualAuth | {} {} | res=401 | Missing x-api-key or session authorization", method, uri);
    Err(AppError::Unauthorized("Missing x-api-key header or valid session authorization".to_string()))
}

pub async fn auth_middleware(
    mut req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    // Extract Authorization header or query parameter token (for SSE/EventSource)
    let token = if let Some(auth_header) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
    {
        if !auth_header.starts_with("Bearer ") {
            return Err(StatusCode::UNAUTHORIZED);
        }
        auth_header[7..].to_string()
    } else if let Some(query_str) = req.uri().query() {
        // Fallback to ?token= query parameter (for browser EventSource connections)
        let token_param = query_str.split('&').find_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            let key = parts.next()?;
            let value = parts.next()?;
            if key == "token" {
                Some(value.to_string())
            } else {
                None
            }
        });
        token_param.ok_or(StatusCode::UNAUTHORIZED)?
    } else {
        return Err(StatusCode::UNAUTHORIZED);
    };

    // Decode and validate JWT
    let token_data = decode::<Claims>(
        &token,
        &DecodingKey::from_secret(get_config().jwt_secret.as_ref()),
        &Validation::default(),
    )
    .map_err(|e| {
        eprintln!("JWT decode error: {}", e);
        StatusCode::UNAUTHORIZED
    })?;

    // Create AuthUser from claims
    let auth_user = AuthUser {
        id: token_data.claims.user_id,
        username: token_data.claims.sub,
        role: token_data.claims.role,
    };

    // Insert auth user into request extensions
    req.extensions_mut().insert(auth_user);

    Ok(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{encode, EncodingKey, Header};

    #[test]
    fn test_jwt_claims_encode_decode() {
        let user_id = Uuid::new_v4();
        let claims = Claims {
            sub: "testuser".to_string(),
            exp: (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp() as usize,
            role: user::Role::User,
            user_id,
        };

        let secret = "testsecret1234567890";
        let token = encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(secret.as_bytes()),
        ).expect("Failed to encode JWT");

        let decoded = decode::<Claims>(
            &token,
            &DecodingKey::from_secret(secret.as_bytes()),
            &Validation::default(),
        ).expect("Failed to decode JWT");

        assert_eq!(decoded.claims.sub, "testuser");
        assert_eq!(decoded.claims.user_id, user_id);
    }
}
