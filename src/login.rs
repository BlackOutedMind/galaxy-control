//! Samsung account sign-in and certificate refresh.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use crate::auth::{Credentials, DeviceRegistration, SamsungOAuth};

/// Signs in through the browser, or with `interactive` off renews the stored sign-in.
pub async fn login(adapter: &str, interactive: bool) -> Result<Credentials> {
    let stored = Credentials::load()?;
    let mut oauth = match &stored {
        Some(stored) => SamsungOAuth::from_credentials(stored)?,
        None if interactive => SamsungOAuth::new("")?,
        None => bail!("not signed in yet; run `galaxy-control login`"),
    };
    let session = bluer::Session::new().await.context("connect to BlueZ")?;
    let address = session
        .adapter(adapter)?
        .address()
        .await
        .with_context(|| format!("read the address of {adapter}"))?;
    oauth.set_bt_address(&address.to_string())?;

    if interactive {
        let entry = oauth.get_entry_point().await?;
        let param = oauth.build_svc_param(&entry)?;
        let url = oauth.authorize_url(&entry, &param)?;
        let callback = oauth.interactive_login(&url).await?;
        oauth.authenticate(&callback).await?;
    }
    oauth.get_service_token().await?;

    let previous = stored.filter(|s| {
        !s.registration_id.is_empty()
            && !s.cloud_token.is_empty()
            && oauth.user_id() == Some(s.user_id.as_str())
    });
    let registration = match previous {
        None => oauth.register_device().await?,
        Some(s) => {
            let current = DeviceRegistration {
                registration_id: s.registration_id,
                cloud_token: s.cloud_token,
                expires_at: s.cloud_expires,
            };
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
            if current.expires_at <= now + 120 {
                oauth.renew_cloud_token(&current).await?
            } else {
                current
            }
        }
    };
    oauth.set_registration(&registration);
    let bundle = oauth.enroll_certificate(&registration).await?;
    let credentials = oauth.credentials(&bundle);
    credentials.save()?;
    Ok(credentials)
}
