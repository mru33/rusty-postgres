//! A small path-and-method router.
//!
//! Patterns are made of literal segments and `:name` parameters, e.g.
//! `/api/servers/:id`. Matching normalizes repeated and trailing slashes.
//! When a path matches but no method does, the router returns `405` with an
//! `Allow` header; an unknown path returns `404`.

use std::collections::HashMap;

use crate::error::{Error, Result};
use crate::http::{Method, Request, Response};

type Handler<C> = Box<dyn Fn(&Request, &C) -> Result<Response> + Send + Sync>;

enum Segment {
    Literal(String),
    Param(String),
}

struct Route<C> {
    method: Method,
    segments: Vec<Segment>,
    handler: Handler<C>,
}

impl<C> Route<C> {
    fn matches(&self, path_segments: &[&str]) -> Option<HashMap<String, String>> {
        if self.segments.len() != path_segments.len() {
            return None;
        }
        let mut params = HashMap::new();
        for (pattern, actual) in self.segments.iter().zip(path_segments.iter()) {
            match pattern {
                Segment::Literal(literal) if literal == actual => {}
                Segment::Literal(_) => return None,
                Segment::Param(name) => {
                    params.insert(name.clone(), (*actual).to_owned());
                }
            }
        }
        Some(params)
    }
}

/// Maps requests to handlers.
///
/// `C` is the context passed to every handler (for the server it is
/// [`crate::AppServices`]).
pub struct Router<C> {
    routes: Vec<Route<C>>,
}

impl<C> Default for Router<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C> Router<C> {
    /// Creates an empty router.
    pub fn new() -> Self {
        Self { routes: Vec::new() }
    }

    /// Registers a handler for `method` and `pattern`.
    pub fn add<F>(&mut self, method: Method, pattern: &str, handler: F)
    where
        F: Fn(&Request, &C) -> Result<Response> + Send + Sync + 'static,
    {
        self.routes.push(Route {
            method,
            segments: parse_pattern(pattern),
            handler: Box::new(handler),
        });
    }

    /// Number of registered routes.
    pub fn len(&self) -> usize {
        self.routes.len()
    }

    /// Whether no routes are registered.
    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// Dispatches a request, filling in path parameters.
    ///
    /// `HEAD` falls back to a matching `GET` route; the connection layer omits
    /// the body while keeping `Content-Length`.
    pub fn dispatch(&self, request: &mut Request, context: &C) -> Result<Response> {
        let path_segments = split_path(&request.path);
        let mut allowed: Vec<Method> = Vec::new();
        for route in &self.routes {
            let Some(params) = route.matches(&path_segments) else {
                continue;
            };
            let method_matches = route.method == request.method
                || (request.method == Method::Head && route.method == Method::Get);
            if !method_matches {
                if !allowed.contains(&route.method) {
                    allowed.push(route.method);
                }
                continue;
            }
            request.params = params;
            return (route.handler)(request, context);
        }
        if allowed.is_empty() {
            Err(Error::not_found(format!(
                "no route for {} {}",
                request.method, request.path
            )))
        } else {
            let names: Vec<&str> = allowed.iter().map(|method| method.as_str()).collect();
            Err(Error::method_not_allowed(&names))
        }
    }
}

fn parse_pattern(pattern: &str) -> Vec<Segment> {
    split_path(pattern)
        .into_iter()
        .map(|segment| match segment.strip_prefix(':') {
            Some(name) if !name.is_empty() => Segment::Param(name.to_owned()),
            _ => Segment::Literal(segment.to_owned()),
        })
        .collect()
}

fn split_path(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .collect()
}
