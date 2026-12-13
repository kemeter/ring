//! The OpenAPI document `GET /openapi.json` serves.
//!
//! The paths come from the handlers' `#[utoipa::path]`, merged by `routes!` in
//! [`crate::api::server::router`]. A handler lists what is its own: its success
//! response and the errors only it answers. The errors every route shares are
//! added here by [`complete_document`], from the same facts the server
//! acts on: whether the route is public, the scope [`scope_for_route`] gives
//! it, and whether it takes a body.

use axum::http::Method;
use std::collections::BTreeSet;
use utoipa::openapi::schema::{AdditionalProperties, ArrayItems, Schema};
use utoipa::openapi::security::{
    ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityRequirement, SecurityScheme,
};
use utoipa::openapi::{Content, PathItem, Ref, RefOr, Response, ResponseBuilder, path::Operation};
use utoipa::{Modify, OpenApi};

use crate::api::auth::scope_for_route;
use crate::api::validation::Problem;

/// The document's header and how a client authenticates.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "Ring",
        description = "Ring's HTTP API. Every error that is not listed with a body may answer one of its own, or none.",
        license(name = "MIT")
    ),
    // Schemas only a query parameter refers to: utoipa collects those of
    // bodies, not those of parameters.
    components(schemas(
        Problem,
        ErrorMessage,
        crate::models::deployments::DeploymentStatus,
        crate::models::deployments::Reason
    )),
    modifiers(&SecuritySchemes),
    security(("bearer" = []))
)]
pub(crate) struct ApiDoc;

struct SecuritySchemes;

impl Modify for SecuritySchemes {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        // utoipa fills it from the crate's `authors`: not a support contact.
        openapi.info.contact = None;
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearer",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .description(Some(
                        "A login session token or a personal access token, as `Authorization: Bearer <token>`.",
                    ))
                    .build(),
            ),
        );
        components.add_security_scheme(
            "ticket",
            SecurityScheme::ApiKey(ApiKey::Query(ApiKeyValue::with_description(
                "ticket",
                "A stream ticket from `POST /auth/stream-ticket`, for a client that cannot set a header on an EventSource or a WebSocket.",
            ))),
        );
    }
}

/// The body of the errors that are not RFC 7807 problems: the auth layer's
/// `401` and `403`, and a few handlers'.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)]
pub(crate) struct ErrorMessage {
    error: String,
}

/// Adds the errors that depend on the route's kind rather than on the handler,
/// unless the handler already lists that status:
///
/// - every route behind the auth layer answers `401`, and `403` when it
///   requires a scope (`/logout` requires none);
/// - every route that takes a JSON body answers `400`, `413`, `415` and `422`
///   from [`crate::api::json::ApiJson`].
///
/// It also closes every object a request body reaches with
/// `additionalProperties: false`, since `ApiJson` refuses unknown keys at any
/// depth. The schemas a response shares with a request are closed as well:
/// the server never writes a key its types do not declare.
pub(crate) fn complete_document(document: &mut utoipa::openapi::OpenApi) {
    let mut request_schemas = BTreeSet::new();
    for (path, item) in document.paths.paths.iter_mut() {
        for (method, operation) in operations(item) {
            let public = operation
                .security
                .as_ref()
                .is_some_and(|requirements| requirements.contains(&SecurityRequirement::default()));
            let scope = scope_for_route(&method, path);
            let takes_body = operation.request_body.is_some();
            if let Some(RefOr::T(body)) = operation.request_body.as_mut() {
                for content in body.content.values_mut() {
                    if let RefOr::T(Content {
                        schema: Some(schema),
                        ..
                    }) = content
                    {
                        close(schema, &mut request_schemas);
                    }
                }
            }
            let responses = &mut operation.responses.responses;
            let mut add = |status: &str, response: Response| {
                responses
                    .entry(status.to_string())
                    .or_insert(RefOr::T(response));
            };

            if !public {
                add(
                    "401",
                    error(
                        "Missing, invalid or revoked token",
                        "ErrorMessage",
                        "application/json",
                    ),
                );
                if let Some(scope) = scope {
                    add(
                        "403",
                        error(
                            &format!(
                                "The token lacks the `{scope}` scope, or access to the namespace involved"
                            ),
                            "ErrorMessage",
                            "application/json",
                        ),
                    );
                }
            }

            if takes_body {
                let problem = "application/problem+json";
                add("400", error("The body is not JSON", "Problem", problem));
                add("413", error("The body is over 2 MiB", "Problem", problem));
                add(
                    "415",
                    error("The `Content-Type` is not JSON", "Problem", problem),
                );
                add(
                    "422",
                    error("A field is missing, invalid or unknown", "Problem", problem),
                );
            }
        }
    }
    close_reachable_schemas(document, request_schemas);
}

/// Closes the named component schemas, and the ones they reach.
fn close_reachable_schemas(document: &mut utoipa::openapi::OpenApi, mut pending: BTreeSet<String>) {
    let Some(components) = document.components.as_mut() else {
        return;
    };
    let mut closed = BTreeSet::new();
    while let Some(name) = pending.pop_first() {
        if !closed.insert(name.clone()) {
            continue;
        }
        if let Some(schema) = components.schemas.get_mut(&name) {
            close(schema, &mut pending);
        }
    }
}

/// Sets `additionalProperties: false` on every object of `schema` that has
/// properties and says nothing of other keys (a map already does), and
/// records the component schemas it refers to in `refs`.
fn close(schema: &mut RefOr<Schema>, refs: &mut BTreeSet<String>) {
    let schema = match schema {
        RefOr::Ref(reference) => {
            if let Some(name) = reference.ref_location.strip_prefix("#/components/schemas/") {
                refs.insert(name.to_string());
            }
            return;
        }
        RefOr::T(schema) => schema,
    };
    match schema {
        Schema::Object(object) => {
            for property in object.properties.values_mut() {
                close(property, refs);
            }
            match object.additional_properties.as_deref_mut() {
                Some(AdditionalProperties::RefOr(values)) => close(values, refs),
                Some(AdditionalProperties::FreeForm(_)) => {}
                None if !object.properties.is_empty() => {
                    object.additional_properties =
                        Some(Box::new(AdditionalProperties::FreeForm(false)));
                }
                None => {}
            }
        }
        Schema::Array(array) => {
            if let ArrayItems::RefOrSchema(items) = &mut array.items {
                close(items, refs);
            }
        }
        Schema::OneOf(one_of) => one_of.items.iter_mut().for_each(|item| close(item, refs)),
        Schema::AllOf(all_of) => all_of.items.iter_mut().for_each(|item| close(item, refs)),
        Schema::AnyOf(any_of) => any_of.items.iter_mut().for_each(|item| close(item, refs)),
        _ => {}
    }
}

fn operations(item: &mut PathItem) -> impl Iterator<Item = (Method, &mut Operation)> {
    [
        (Method::GET, item.get.as_mut()),
        (Method::POST, item.post.as_mut()),
        (Method::PUT, item.put.as_mut()),
        (Method::PATCH, item.patch.as_mut()),
        (Method::DELETE, item.delete.as_mut()),
    ]
    .into_iter()
    .filter_map(|(method, operation)| operation.map(|operation| (method, operation)))
}

fn error(description: &str, schema: &str, content_type: &str) -> Response {
    ResponseBuilder::new()
        .description(description)
        .content(
            content_type,
            Content::new(Some(Ref::from_schema_name(schema))),
        )
        .build()
}
