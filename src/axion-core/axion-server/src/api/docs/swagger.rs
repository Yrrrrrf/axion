//! Swagger UI renderer (`/docs` and `/docs/oauth2-redirect`).
use super::escape_title;

pub(crate) fn html(name: &str) -> String {
    format!(
        r#"<!DOCTYPE html><html><head><meta charset="utf-8"><title>{} - Swagger UI</title>
<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/swagger-ui.css"></head>
<body><div id="swagger-ui"></div><script src="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/swagger-ui-bundle.js"></script>
<script>SwaggerUIBundle({{url:'openapi.json',dom_id:'#swagger-ui',deepLinking:true,oauth2RedirectUrl:new URL('docs/oauth2-redirect',location.href).href}});</script></body></html>"#,
        escape_title(name)
    )
}

pub(crate) const OAUTH_REDIRECT: &str = r#"<!DOCTYPE html><html><head><title>Swagger UI: OAuth2 Redirect</title></head><body><script>
const oauth=window.opener?.swaggerUIRedirectOauth2;
if(oauth){const query=new URLSearchParams((location.hash||location.search).slice(1));
oauth.callback({auth:oauth.auth,token:Object.fromEntries(query),isValid:query.get('state')===oauth.state,redirectUrl:oauth.redirectUrl});}
window.close();</script></body></html>"#;
