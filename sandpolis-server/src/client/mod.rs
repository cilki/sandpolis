use crate::ServerUrl;
use crate::user::ClientAuthToken;
use crate::user::UserName;
use anyhow::Result;
use native_db::ToKey;
use native_model::Model;
use sandpolis_instance::database::DataIdentifier;
use sandpolis_macros::data;

/// Clients can save servers to make subsequent logins faster.
#[data]
pub struct SavedServerData {
    pub address: ServerUrl,
    pub token: ClientAuthToken,
    pub user: UserName,
}

impl super::ServerManager {
    pub fn save_server(&self, data: SavedServerData) -> Result<()> {
        self.servers.push(data)?;
        Ok(())
    }

    pub fn remove_server(&self, id: DataIdentifier) -> Result<()> {
        self.servers.remove(id)?;
        Ok(())
    }

    /// Record a fresh auth token (and the user it belongs to) for a saved
    /// server, updating the existing entry rather than adding a duplicate.
    pub fn update_server_token(
        &self,
        url: &ServerUrl,
        user: UserName,
        token: ClientAuthToken,
    ) -> Result<()> {
        for server in self.servers.iter() {
            if server.read().address == *url {
                return server.update(|data| {
                    data.user = user.clone();
                    data.token = token.clone();
                    Ok(())
                });
            }
        }

        self.save_server(SavedServerData {
            address: url.clone(),
            token,
            user,
            _id: DataIdentifier::default(),
            _revision: sandpolis_instance::database::DataRevision::Latest(0),
            _creation: sandpolis_instance::database::DataCreation::default(),
        })
    }

    /// The saved auth token for a server, if a usable (non-empty, unexpired)
    /// one is on record.
    pub fn saved_token(&self, url: &ServerUrl) -> Option<ClientAuthToken> {
        self.servers.iter().find_map(|server| {
            let data = server.read();
            (data.address == *url && data.token.is_usable()).then(|| data.token.clone())
        })
    }

    /// Who last logged in to a server, if anyone has. A server is saved with a
    /// placeholder user before its first login, so what tells the two apart is
    /// the token, expired or not.
    pub fn saved_user(&self, url: &ServerUrl) -> Option<UserName> {
        self.servers.iter().find_map(|server| {
            let data = server.read();
            (data.address == *url && !data.token.0.is_empty()).then(|| data.user.clone())
        })
    }
}

#[cfg(test)]
mod test_login {
    use super::*;
    use crate::{ServerConnection, ServerManager, ServerStratum};
    #[cfg(feature = "server")]
    use crate::{banner::ServerBannerData, ownership::OwnershipData};
    use sandpolis_instance::domain::DomainData;
    use sandpolis_instance::network::liveness::LivenessData;
    use sandpolis_instance::network::{ConnectionData, NetworkManager, NetworkManagerData};
    use sandpolis_instance::notification::NotificationData;
    use sandpolis_instance::realm::{RealmCert, RealmData, RealmManager};
    use sandpolis_instance::{ClusterId, InstanceIdentityData, InstanceManagerData, InstanceType};

    /// A client holding a realm cert, and its connection to the server that
    /// cert names. Nothing is dialed.
    async fn client() -> Result<(ServerManager, ServerConnection)> {
        let _ = wtransport::tls::rustls::crypto::aws_lc_rs::default_provider().install_default();

        let db = sandpolis_instance::test_db!(
            InstanceIdentityData,
            InstanceManagerData,
            DomainData,
            NotificationData,
            NetworkManagerData,
            ConnectionData,
            LivenessData,
            RealmData,
            RealmCert,
            SavedServerData,
            #[cfg(feature = "server")]
            ServerBannerData,
            #[cfg(feature = "server")]
            OwnershipData,
        );
        let url: ServerUrl = "127.0.0.1:8768/default".parse()?;
        let ca = RealmCert::new_cluster(ClusterId::default(), url.realm.clone())?;
        let realms = RealmManager::for_endpoint(vec![ca.endpoint_cert(&url)?], db.clone())?;
        let network = NetworkManager::new(db.clone()).await?;
        let server = ServerManager::new(
            db,
            network,
            realms,
            ServerStratum::Global,
            InstanceType::Client,
        )
        .await?;
        let connection = server.connect_server(url)?;
        Ok((server, connection))
    }

    /// A token that expires `in_seconds` from now.
    fn token(in_seconds: i64) -> ClientAuthToken {
        use base64::prelude::*;
        let exp = chrono::Utc::now().timestamp() + in_seconds;
        let claims = BASE64_URL_SAFE_NO_PAD.encode(format!("{{\"exp\":{exp}}}"));
        ClientAuthToken(format!("header.{claims}.signature"))
    }

    /// The server logs each session it refuses as an authentication failure,
    /// so a client that kept dialing without a login would get itself banned.
    #[tokio::test]
    async fn a_missing_login_is_awaited() -> Result<()> {
        let (_, mut connection) = client().await?;
        assert!(!connection.awaiting_login(), "an open realm wants no login");

        connection.banner.users_configured = true;
        assert!(connection.awaiting_login());
        *connection.token.write().unwrap() = Some(token(-60));
        assert!(connection.awaiting_login(), "the token has expired");
        *connection.token.write().unwrap() = Some(token(60));
        assert!(!connection.awaiting_login());
        Ok(())
    }

    /// Attaching with a realm cert saves the server before anyone has logged in
    /// to it, and the placeholder user that is saved with is nobody to suggest.
    /// Whoever did log in still is once their token has expired.
    #[tokio::test]
    async fn only_a_user_who_logged_in_is_suggested() -> Result<()> {
        let (server, connection) = client().await?;
        let url = &connection.url;

        server.update_server_token(url, UserName::default(), ClientAuthToken(String::new()))?;
        assert_eq!(server.saved_user(url), None);

        let alice: UserName = "alice".parse()?;
        server.update_server_token(url, alice.clone(), token(-60))?;
        assert_eq!(server.saved_user(url), Some(alice));
        Ok(())
    }

    /// The server has the last word, over both the banner and a token that
    /// looks fine from here.
    #[tokio::test]
    async fn a_refused_token_is_not_presented_again() -> Result<()> {
        let (_, connection) = client().await?;
        let (first, second) = (token(60), token(120));

        *connection.token.write().unwrap() = Some(first.clone());
        connection.login_refused(Some(first.clone()));
        assert!(connection.awaiting_login());

        // A login that completed while the old token was being refused stands.
        *connection.token.write().unwrap() = Some(second);
        connection.login_refused(Some(first));
        assert!(!connection.awaiting_login());
        Ok(())
    }
}
