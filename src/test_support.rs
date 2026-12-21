use std::{error::Error, io};

use axum::Router;
use tokio::{net::TcpListener, task::JoinHandle};
use url::Url;

pub struct MockServer {
    pub url: Url,
    task: JoinHandle<io::Result<()>>,
}

impl MockServer {
    pub async fn start(router: Router) -> Result<Self, Box<dyn Error>> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let url = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let task = tokio::spawn(async move { axum::serve(listener, router).await });
        Ok(Self { url, task })
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
