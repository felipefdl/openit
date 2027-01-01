use std::sync::Arc;
#[cfg(test)]
use std::{
  collections::HashMap,
  sync::{Mutex, MutexGuard, PoisonError},
};

use std::time::Duration;

use futures::future::BoxFuture;
use openit_core::resource::{self, DomainFamily, Resolved};
use url::Url;

use crate::image_decode::MAX_IMAGE_BYTES;

/// Fetches remote resources after the caller has checked their permission family.
pub trait RemoteFetcher: Send + Sync + 'static {
  /// Fetches one remote resource, following only redirects covered by `family`.
  fn fetch(&self, url: Url, family: DomainFamily) -> BoxFuture<'static, Result<Vec<u8>, FetchError>>;
}

/// One HTTP answer, before redirects are followed.
#[derive(Clone)]
struct Reply {
  status: u16,
  location: Option<String>,
  body: Vec<u8>,
}

/// Sends one GET. It never follows a redirect, because every hop has to pass
/// the permission check first.
trait Transport: Send + Sync + 'static {
  fn get(&self, url: Url) -> BoxFuture<'static, Result<Reply, FetchError>>;
}

/// The network, on the same `reqwest` the updater uses. It needs a Tokio
/// reactor, which GPUI's executor is not, so requests run on one thread here.
struct Network {
  client: reqwest::Client,
  runtime: tokio::runtime::Runtime,
}

impl Network {
  fn new() -> Result<Self, String> {
    let client = reqwest::Client::builder()
      .user_agent(concat!("openit/", env!("CARGO_PKG_VERSION")))
      .redirect(reqwest::redirect::Policy::none())
      .connect_timeout(Duration::from_secs(10))
      .read_timeout(Duration::from_secs(30))
      .build()
      .map_err(|error| error.to_string())?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
      .worker_threads(1)
      .thread_name("openit-http")
      .enable_all()
      .build()
      .map_err(|error| error.to_string())?;
    Ok(Self { client, runtime })
  }
}

impl Transport for Network {
  fn get(&self, url: Url) -> BoxFuture<'static, Result<Reply, FetchError>> {
    let request = self.client.get(url);
    let reply = self.runtime.spawn(async move {
      let response = request.send().await.map_err(transport_error)?;
      let status = response.status().as_u16();
      let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|location| location.to_str().ok())
        .map(str::to_owned);
      let body = if (200..300).contains(&status) {
        read_body(response).await?
      } else {
        Vec::new()
      };
      Ok(Reply { status, location, body })
    });
    Box::pin(async move { reply.await.map_err(transport_error)? })
  }
}

fn transport_error(error: impl std::fmt::Display) -> FetchError {
  FetchError::Transport(error.to_string())
}

/// Read a body up to the image limit, so an endless one cannot fill memory.
async fn read_body(mut response: reqwest::Response) -> Result<Vec<u8>, FetchError> {
  let limit = usize::try_from(MAX_IMAGE_BYTES).unwrap_or(usize::MAX);
  let mut body = Vec::new();
  while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
    if body.len().saturating_add(chunk.len()) > limit {
      return Err(FetchError::TooLarge);
    }
    body.extend_from_slice(&chunk);
  }
  Ok(body)
}

/// HTTP-backed implementation of [`RemoteFetcher`].
///
/// A network that could not start is kept as its reason, which every fetch
/// then reports in the document that asked.
pub struct HttpFetcher(Result<Arc<dyn Transport>, String>);

impl HttpFetcher {
  /// A fetcher on the network.
  pub fn new() -> Self {
    Self(Network::new().map(|network| -> Arc<dyn Transport> { Arc::new(network) }))
  }

  #[cfg(test)]
  fn over(transport: Arc<dyn Transport>) -> Self {
    Self(Ok(transport))
  }
}

impl RemoteFetcher for HttpFetcher {
  fn fetch(&self, url: Url, family: DomainFamily) -> BoxFuture<'static, Result<Vec<u8>, FetchError>> {
    let transport = self.0.clone().map_err(FetchError::Transport);
    Box::pin(async move { fetch_remote(transport?, url, family).await })
  }
}

/// Global remote fetcher used by document views.
pub struct Fetcher(pub Arc<dyn RemoteFetcher>);

impl gpui_kit::Global for Fetcher {}

/// Failure while fetching a remote resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
  /// The server returned a non-success HTTP status.
  Status(u16),
  /// A redirect target was outside the initially approved domain family.
  RedirectLeftFamily(String),
  /// The response required more than the permitted redirect hops.
  TooManyRedirects,
  /// The response body exceeded the image byte limit.
  TooLarge,
  /// The HTTP transport or response body could not be read.
  Transport(String),
}

impl std::fmt::Display for FetchError {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Status(status) => write!(formatter, "HTTP status {status}"),
      Self::RedirectLeftFamily(host) => write!(formatter, "redirect left domain family at {host}"),
      Self::TooManyRedirects => formatter.write_str("too many redirects"),
      Self::TooLarge => formatter.write_str("response body is too large"),
      Self::Transport(error) => write!(formatter, "HTTP transport error: {error}"),
    }
  }
}

const MAX_REDIRECT_HOPS: usize = 5;

async fn fetch_remote(
  transport: Arc<dyn Transport>,
  mut current_url: Url,
  family: DomainFamily,
) -> Result<Vec<u8>, FetchError> {
  let mut redirect_hops = 0;
  loop {
    let reply = transport.get(current_url.clone()).await?;
    match reply.status {
      301 | 302 | 303 | 307 | 308 => {
        if redirect_hops >= MAX_REDIRECT_HOPS {
          return Err(FetchError::TooManyRedirects);
        }
        redirect_hops += 1;
        let Some(location) = reply.location else {
          return Err(FetchError::Transport("redirect response missing Location header".to_owned()));
        };
        let next = current_url.join(&location).map_err(transport_error)?;
        let next_text = next.to_string();
        let next_host = next.host_str().map(str::to_owned);
        let resolved = resource::resolve(&next_text, None);
        let Resolved::Remote(next) = resolved else {
          return Err(FetchError::RedirectLeftFamily(next_host.unwrap_or(next_text)));
        };
        let Some(host) = next.host_str() else {
          return Err(FetchError::RedirectLeftFamily(next.to_string()));
        };
        if !family.covers(host) {
          return Err(FetchError::RedirectLeftFamily(host.to_owned()));
        }
        current_url = next;
      },
      200..=299 => return Ok(reply.body),
      status => return Err(FetchError::Status(status)),
    }
  }
}

#[cfg(test)]
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
  mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// In-memory fetcher for document image tests.
#[cfg(test)]
#[expect(
  clippy::type_complexity,
  reason = "the fake response table mirrors the requested production fetch result"
)]
pub struct FakeFetcher {
  responses: Mutex<HashMap<String, Result<Vec<u8>, FetchError>>>,
  calls: Mutex<Vec<String>>,
}

#[cfg(test)]
impl FakeFetcher {
  pub(crate) fn new(responses: HashMap<String, Result<Vec<u8>, FetchError>>) -> Self {
    Self {
      responses: Mutex::new(responses),
      calls: Mutex::new(Vec::new()),
    }
  }

  pub(crate) fn calls(&self) -> Vec<String> {
    lock(&self.calls).clone()
  }
}

#[cfg(test)]
impl RemoteFetcher for FakeFetcher {
  fn fetch(&self, url: Url, _family: DomainFamily) -> BoxFuture<'static, Result<Vec<u8>, FetchError>> {
    let key = url.to_string();
    lock(&self.calls).push(key.clone());
    let result = lock(&self.responses)
      .get(&key)
      .cloned()
      .unwrap_or_else(|| Err(FetchError::Transport(format!("no fake response for {key}"))));
    Box::pin(async move { result })
  }
}

#[expect(clippy::future_not_send, reason = "GPUI test contexts are single-threaded")]
#[cfg(test)]
mod tests {
  use super::*;
  use openit_core::resource::DomainFamily;

  /// Answers from a table and records every URL asked for.
  struct TableTransport {
    replies: HashMap<String, Reply>,
    calls: Mutex<Vec<String>>,
  }

  impl TableTransport {
    fn new(routes: impl IntoIterator<Item = (String, Reply)>) -> Arc<Self> {
      Arc::new(Self {
        replies: routes.into_iter().collect(),
        calls: Mutex::new(Vec::new()),
      })
    }

    fn calls(&self) -> Vec<String> {
      lock(&self.calls).clone()
    }
  }

  impl Transport for TableTransport {
    fn get(&self, url: Url) -> BoxFuture<'static, Result<Reply, FetchError>> {
      let url = url.to_string();
      lock(&self.calls).push(url.clone());
      let reply = self.replies.get(&url).cloned();
      Box::pin(async move { reply.ok_or_else(|| FetchError::Transport(format!("unexpected request: {url}"))) })
    }
  }

  fn response(status: u16, location: Option<&str>, body: impl Into<Vec<u8>>) -> Reply {
    Reply {
      status,
      location: location.map(str::to_owned),
      body: body.into(),
    }
  }

  /// Serve one HTTP answer on this machine and return its address.
  fn serve_once(head: &'static str, body: Vec<u8>) -> Url {
    use std::io::{Read as _, Write as _};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/x", listener.local_addr().unwrap())).unwrap();
    std::thread::spawn(move || {
      let (mut stream, _) = listener.accept().unwrap();
      let _ = stream.read(&mut [0; 4096]);
      let _ = stream.write_all(head.as_bytes());
      let _ = stream.write_all(&body);
    });
    url
  }

  #[test]
  fn the_network_reports_a_redirect_instead_of_following_it() {
    let url = serve_once(
      "HTTP/1.1 302 Found\r\nLocation: https://evil.test/\r\nContent-Length: 0\r\n\r\n",
      Vec::new(),
    );
    let reply = futures::executor::block_on(Network::new().unwrap().get(url)).unwrap();
    assert_eq!((reply.status, reply.location.as_deref()), (302, Some("https://evil.test/")));
  }

  #[test]
  fn the_network_stops_reading_at_the_image_limit() {
    let body = vec![0; usize::try_from(MAX_IMAGE_BYTES + 1).unwrap()];
    let url = serve_once("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n", body);
    let reply = futures::executor::block_on(Network::new().unwrap().get(url));
    assert_eq!(reply.err(), Some(FetchError::TooLarge));
  }

  #[gpui_kit::test]
  async fn follows_redirects_inside_the_family(_cx: &mut gpui_kit::TestAppContext) {
    let start = "https://a.github.com/x";
    let middle = "https://b.github.com/y";
    let client = TableTransport::new([
      (start.to_owned(), response(302, Some(middle), Vec::new())),
      (middle.to_owned(), response(200, None, b"ok".to_vec())),
    ]);
    let fetcher = HttpFetcher::over(client.clone());

    let result = fetcher
      .fetch(Url::parse(start).unwrap(), DomainFamily::of_host("a.github.com"))
      .await;

    assert_eq!(result.unwrap(), b"ok");
    assert_eq!(client.calls(), vec![start, middle]);
  }

  #[gpui_kit::test]
  async fn rejects_redirects_outside_the_family(_cx: &mut gpui_kit::TestAppContext) {
    let start = "https://a.github.com/x";
    let evil = "https://evil.test/y";
    let client = TableTransport::new([(start.to_owned(), response(302, Some(evil), Vec::new()))]);
    let fetcher = HttpFetcher::over(client.clone());

    let result = fetcher
      .fetch(Url::parse(start).unwrap(), DomainFamily::of_host("a.github.com"))
      .await;

    assert_eq!(result, Err(FetchError::RedirectLeftFamily("evil.test".to_owned())));
    assert_eq!(client.calls(), vec![start]);
  }

  #[gpui_kit::test]
  async fn rejects_redirects_between_private_suffix_tenants(_cx: &mut gpui_kit::TestAppContext) {
    let start = "https://a.foo.appspot.com/x";
    let evil = "https://evil.appspot.com/y";
    let client = TableTransport::new([(start.to_owned(), response(302, Some(evil), Vec::new()))]);
    let fetcher = HttpFetcher::over(client.clone());

    let result = fetcher
      .fetch(Url::parse(start).unwrap(), DomainFamily::of_host("a.foo.appspot.com"))
      .await;

    assert_eq!(result, Err(FetchError::RedirectLeftFamily("evil.appspot.com".to_owned())));
    assert_eq!(client.calls(), vec![start]);
  }

  #[gpui_kit::test]
  async fn stops_after_five_redirect_hops(_cx: &mut gpui_kit::TestAppContext) {
    let routes = (0..=5)
      .map(|index| {
        let current = format!("https://a.github.com/{index}");
        let next = format!("https://a.github.com/{}", index + 1);
        (current, response(302, Some(&next), Vec::new()))
      })
      .collect::<Vec<_>>();
    let client = TableTransport::new(routes);
    let fetcher = HttpFetcher::over(client.clone());

    let result = fetcher
      .fetch(
        Url::parse("https://a.github.com/0").unwrap(),
        DomainFamily::of_host("a.github.com"),
      )
      .await;

    assert_eq!(result, Err(FetchError::TooManyRedirects));
    assert_eq!(client.calls().len(), 6);
    assert_eq!(client.calls().last(), Some(&"https://a.github.com/5".to_owned()));
  }

  #[gpui_kit::test]
  async fn returns_http_status_errors(_cx: &mut gpui_kit::TestAppContext) {
    let start = "https://a.github.com/x";
    let client = TableTransport::new([(start.to_owned(), response(404, None, Vec::new()))]);
    let fetcher = HttpFetcher::over(client);

    let result = fetcher
      .fetch(Url::parse(start).unwrap(), DomainFamily::of_host("a.github.com"))
      .await;

    assert_eq!(result, Err(FetchError::Status(404)));
  }
}
