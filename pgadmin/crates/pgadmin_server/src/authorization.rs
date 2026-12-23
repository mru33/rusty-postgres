//! Role-based authorization middleware.
//!
//! The requirement for each route is derived from its method and path. The
//! middleware runs after the session is attached and rejects requests with
//! `401` when unauthenticated or `403` when the role is insufficient.

use crate::app::AppServices;
use crate::error::{Error, Result};
use crate::http::{Method, Request, Response};
use crate::middleware::Middleware;
use crate::users::Role;

/// Access requirement for a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// No session needed.
    Public,
    /// Any authenticated user.
    Authenticated,
    /// Operator or admin.
    Operator,
    /// Admin only.
    Admin,
    /// The user themself or an admin.
    PasswordSelfOrAdmin,
}

/// Returns the access requirement for a method and path.
pub fn required_access(method: Method, path: &str) -> Access {
    if path == "/api/session" {
        return if method == Method::Post {
            Access::Public
        } else {
            Access::Authenticated
        };
    }
    if matches!(path, "/api/health" | "/api/ready" | "/api/status") {
        return Access::Public;
    }
    if path == "/metrics" {
        return Access::Authenticated;
    }
    let segments = segments(path);
    if segments.first() != Some(&"api") {
        return Access::Public;
    }
    match segments.get(1).copied() {
        Some("users") => {
            if method == Method::Post && segments.len() == 4 && segments[3] == "password" {
                Access::PasswordSelfOrAdmin
            } else {
                Access::Admin
            }
        }
        Some("audit") => Access::Admin,
        Some("query") => Access::Operator,
        Some("jobs") => Access::Authenticated,
        Some("servers") => {
            if segments.get(3) == Some(&"restore") {
                Access::Admin
            } else if matches!(method, Method::Get | Method::Head) {
                Access::Authenticated
            } else {
                Access::Operator
            }
        }
        _ => Access::Public,
    }
}

/// Enforces [`required_access`] for every request.
#[derive(Debug, Default, Clone, Copy)]
pub struct Authorization;

impl Middleware for Authorization {
    fn request(&self, request: &mut Request, _services: &AppServices) -> Result<Option<Response>> {
        let access = required_access(request.method, &request.path);
        if access == Access::Public {
            return Ok(None);
        }
        let session = request
            .session
            .as_ref()
            .ok_or_else(|| Error::unauthorized("authentication required"))?;
        let allowed = match access {
            Access::Public => true,
            Access::Authenticated => true,
            Access::Operator => session.role.allows(Role::Operator),
            Access::Admin => session.role.allows(Role::Admin),
            Access::PasswordSelfOrAdmin => {
                session.role == Role::Admin
                    || segments(&request.path)
                        .get(2)
                        .and_then(|id| id.parse::<u64>().ok())
                        .is_some_and(|id| id == session.user_id)
            }
        };
        if allowed {
            Ok(None)
        } else {
            Err(Error::forbidden("your role does not permit this operation"))
        }
    }
}

fn segments(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_table_matrix() {
        assert_eq!(
            required_access(Method::Post, "/api/session"),
            Access::Public
        );
        assert_eq!(
            required_access(Method::Delete, "/api/session"),
            Access::Authenticated
        );
        assert_eq!(required_access(Method::Get, "/api/health"), Access::Public);
        assert_eq!(required_access(Method::Get, "/api/ready"), Access::Public);
        assert_eq!(
            required_access(Method::Get, "/metrics"),
            Access::Authenticated
        );
        assert_eq!(
            required_access(Method::Get, "/api/servers"),
            Access::Authenticated
        );
        assert_eq!(
            required_access(Method::Post, "/api/servers"),
            Access::Operator
        );
        assert_eq!(
            required_access(Method::Post, "/api/query"),
            Access::Operator
        );
        assert_eq!(
            required_access(Method::Post, "/api/query/cancel"),
            Access::Operator
        );
        assert_eq!(required_access(Method::Get, "/api/users"), Access::Admin);
        assert_eq!(required_access(Method::Post, "/api/users"), Access::Admin);
        assert_eq!(required_access(Method::Get, "/api/audit"), Access::Admin);
        assert_eq!(required_access(Method::Get, "/"), Access::Public);
    }

    #[test]
    fn password_route_is_self_or_admin() {
        assert_eq!(
            required_access(Method::Post, "/api/users/7/password"),
            Access::PasswordSelfOrAdmin
        );
        // Any other user route stays admin-only, including role and enable.
        assert_eq!(
            required_access(Method::Post, "/api/users/7/role"),
            Access::Admin
        );
        assert_eq!(
            required_access(Method::Post, "/api/users/7/enabled"),
            Access::Admin
        );
    }
}
