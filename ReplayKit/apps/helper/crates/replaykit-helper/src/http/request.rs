// parsed HTTP/1.1 request and route context passed to each route handler
use std::collections::HashMap;
use std::io::BufReader;
use std::net::TcpStream;

pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: String,
    // an upload keeps its body on the wire: the number of bytes it announced and the reader to take them from, which is for the route to read
    pub upload_length: i64,
    pub upload_reader: Option<BufReader<TcpStream>>,
}

impl HttpRequest {
    pub fn header(&self, key: &str) -> Option<&str> {
        self.headers.get(&key.to_ascii_lowercase()).map(String::as_str)
    }
}

// one request as the route handlers see it: the stream to answer on, the request and its query
pub struct RouteRequest<'a> {
    pub stream: &'a mut TcpStream,
    pub req: &'a mut HttpRequest,
}

impl<'a> RouteRequest<'a> {
    pub fn method(&self) -> &str {
        &self.req.method
    }

    pub fn path(&self) -> &str {
        &self.req.path
    }

    pub fn body(&self) -> &str {
        &self.req.body
    }

    pub fn q(&self, key: &str, default: &str) -> String {
        self.req
            .query
            .get(key)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    }

    pub fn q_opt(&self, key: &str) -> Option<&str> {
        self.req.query.get(key).map(String::as_str)
    }

    pub fn q_flag(&self, key: &str) -> bool {
        self.req.query.get(key).is_some_and(|v| v == "1")
    }
}
