//! `emily account`: sign in to the Microsoft account used for the calendar, contacts, mail
//! drafts, reminders (Microsoft To Do) and notes (OneNote) tools.
//!
//! Sign-in uses the device code flow: Emily prints a web address and a short code, and you open
//! the address yourself in any browser. Emily never sees your password. The refresh token goes
//! into the system secret store (Windows Credential Manager) and is never printed.

use anyhow::{Result, bail};
use emily_agent::tools::msgraph::auth::{self, AuthError, DeviceCode, Settings};

use super::{AccountCmd, Ctx};

const SETUP_HINT: &str = "Set up your own free app first: see \"Microsoft account on Windows\" in the README.\n\
Then put its Application (client) ID in the config (emily config edit):\n\n\
    [microsoft]\n    client_id = \"your-application-client-id\"\n";

/// Run an `account` subcommand.
pub async fn run(cmd: AccountCmd, ctx: &Ctx) -> Result<()> {
    match cmd {
        AccountCmd::Login => login(ctx).await,
        AccountCmd::Status => status(ctx).await,
        AccountCmd::Logout => logout(),
    }
}

/// What to print for the user to sign in.
pub fn login_instructions(code: &DeviceCode) -> String {
    format!(
        "To sign in, open this page in your browser:\n\n    {}\n\nand type this code:\n\n    {}\n\n\
         Sign in with the Microsoft account you want Emily to use, then choose Accept.\n\
         Waiting here until you are done (the code works for {} minutes)...\n",
        code.verification_uri,
        code.user_code,
        (code.expires_in / 60).max(1)
    )
}

fn settings(ctx: &Ctx) -> Result<Settings> {
    let cfg = ctx.load_config()?;
    match Settings::from_config(&cfg.microsoft) {
        Ok(s) => Ok(s),
        Err(AuthError::NotConfigured) => {
            bail!("No client_id is set in [microsoft].\n\n{SETUP_HINT}")
        }
        Err(e) => bail!("{e}"),
    }
}

async fn login(ctx: &Ctx) -> Result<()> {
    let settings = settings(ctx)?;
    let http = reqwest::Client::new();
    let code = auth::request_device_code(&http, &settings).await?;
    println!("{}", login_instructions(&code));
    let tokens = auth::wait_for_login(&http, &settings, &code).await?;
    let Some(refresh) = tokens.refresh_token.as_deref() else {
        bail!(
            "Microsoft did not allow Emily to stay signed in (no refresh token). Check that the app registration allows public client flows and that the permissions are added."
        );
    };
    auth::save_refresh_token(refresh)?;
    let who = auth::account_name(&http, &tokens.access_token)
        .await
        .unwrap_or_else(|_| "your Microsoft account".into());
    println!(
        "Signed in as {who}.\nEmily can now use your calendar, contacts, mail drafts, reminders and notes.\nNo restart is needed."
    );
    Ok(())
}

async fn status(ctx: &Ctx) -> Result<()> {
    let cfg = ctx.load_config()?;
    if cfg.microsoft.client_id.trim().is_empty() {
        println!("Not set up: no client_id in [microsoft].\n\n{SETUP_HINT}");
        return Ok(());
    }
    if auth::saved_refresh_token()?.is_none() {
        println!("Not signed in. Run: emily account login");
        return Ok(());
    }
    let http = reqwest::Client::new();
    match auth::access_token(&http, &cfg.microsoft).await {
        Ok(token) => {
            let who = auth::account_name(&http, &token)
                .await
                .unwrap_or_else(|_| "your Microsoft account".into());
            println!("Signed in as {who}.");
        }
        Err(AuthError::Expired) => {
            println!("The saved sign-in no longer works. Run: emily account login");
        }
        Err(e) => bail!("{e}"),
    }
    Ok(())
}

fn logout() -> Result<()> {
    auth::sign_out()?;
    println!(
        "Signed out: the saved sign-in is removed from this computer.\n\
         To also remove Emily's access to your account, open https://account.microsoft.com/privacy/app-access (personal) or https://myapps.microsoft.com (work or school) and remove the app."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_instructions_show_the_address_and_code_but_not_the_secret_code() {
        let code = DeviceCode {
            device_code: "SECRET-DEVICE-CODE".into(),
            user_code: "ABCD1234".into(),
            verification_uri: "https://microsoft.com/devicelogin".into(),
            expires_in: 900,
            interval: Some(5),
        };
        let text = login_instructions(&code);
        assert!(text.contains("https://microsoft.com/devicelogin"));
        assert!(text.contains("ABCD1234"));
        assert!(text.contains("15 minutes"));
        assert!(!text.contains("SECRET"));
    }
}
