use axum::{extract::Request, http::StatusCode, middleware::Next, response::Response};

#[derive(Debug, Clone)]
pub struct AuthenticatedUser {
    pub login: String,
    pub display_name: String,
}

#[derive(Debug, Clone)]
pub struct EmailCheck {
    env: String,
    admin_email: String,
    whitelist: Vec<String>,
}

impl EmailCheck {
    pub fn new(admin_email: String, whitelist: Vec<String>, env: String) -> Self {
        Self {
            admin_email,
            whitelist,
            env,
        }
    }

    fn authenticated_user(&self, req: &Request) -> Result<AuthenticatedUser, StatusCode> {
        if self.env == "local" {
            return Ok(AuthenticatedUser {
                login: "local".to_string(),
                display_name: "Local User".to_string(),
            });
        }

        let login = req
            .headers()
            .get("tailscale-user-login")
            .and_then(|header| header.to_str().ok())
            .filter(|value| !value.trim().is_empty())
            .ok_or(StatusCode::UNAUTHORIZED)?
            .to_string();
        let display_name = req
            .headers()
            .get("tailscale-user-name")
            .and_then(|header| header.to_str().ok())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&login)
            .to_string();

        Ok(AuthenticatedUser {
            login,
            display_name,
        })
    }

    pub async fn admin_middleware(
        self,
        mut req: Request,
        next: Next,
    ) -> Result<Response, StatusCode> {
        let user = self.authenticated_user(&req)?;
        if self.env != "local" && user.login != self.admin_email {
            return Err(StatusCode::FORBIDDEN);
        }

        req.extensions_mut().insert(user);
        Ok(next.run(req).await)
    }

    pub async fn guest_middleware(
        self,
        mut req: Request,
        next: Next,
    ) -> Result<Response, StatusCode> {
        let user = self.authenticated_user(&req)?;
        if self.env != "local"
            && user.login != self.admin_email
            && !self.whitelist.contains(&user.login)
        {
            return Err(StatusCode::FORBIDDEN);
        }

        req.extensions_mut().insert(user);
        Ok(next.run(req).await)
    }
}
