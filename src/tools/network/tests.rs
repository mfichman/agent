use super::*;
use std::{io::Write, net::TcpListener, thread};

const RESULTS: &str = r#"
      <div class="result result--ad"><a class="result__a" href="https://example.net/ad">Ad</a></div>
      <div class="result"><a class="result__a" href="javascript:alert(1)">Ignore me</a></div>
      <div class="result"><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fdocs%3Fa%3D1%26b%3D2&amp;rut=tracking">Rust &amp; <b>Docs</b></a>
        <a class="result__snippet">A <b>short</b> description &lt;3.<script>Ignore me</script></a>
      </div>
      <div class="result"><a class="result__a" href="https://example.org/docs?a=1&amp;b=2">Duplicate</a></div>
      <div class="result"><a class="result__a" href="https://example.org/other">Other</a></div>
    "#;

#[test]
fn validates_query_and_count_before_sending() {
    assert!(web_search("   ", None).unwrap_err().to_string().contains("query"));
    assert!(web_search("docs", Some(&json!(11))).unwrap_err().to_string().contains("Count"));
}

#[test]
fn sends_an_encoded_query_without_credentials_and_returns_only_the_requested_results() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}/html/", listener.local_addr()?);
    let fixture = thread::spawn(move || -> Result<()> {
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte)?;
            headers.push(byte[0]);
        }
        let headers = String::from_utf8(headers)?.to_ascii_lowercase();
        assert!(headers.starts_with("get /html/?q=rust+%26+images http/"));
        assert!(!headers.contains("authorization:") && !headers.contains("x-subscription-token:"));
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{RESULTS}", RESULTS.len())?;
        Ok(())
    });
    let result = search(&endpoint, "rust & images", 1);
    fixture.join().unwrap()?;
    assert_eq!(
        serde_json::from_str::<Value>(&result?)?,
        json!({"source":"DuckDuckGo","results":[
            {"url":"https://example.org/docs?a=1&b=2","title":"Rust & Docs","snippet":"A short description <3."}
        ]})
    );
    Ok(())
}

#[test]
fn distinguishes_no_results_from_blocked_or_unrecognized_pages() -> Result<()> {
    let result: Value = serde_json::from_str(&parse(RESULTS, 10)?)?;
    assert_eq!(result["results"].as_array().unwrap().len(), 2);
    assert_eq!(result["results"][1], json!({"url":"https://example.org/other","title":"Other","snippet":""}));
    let empty: Value = serde_json::from_str(&parse("<div class='no-results'>No results</div>", 5)?)?;
    assert_eq!(empty["results"], json!([]));
    assert_eq!(parse("<form id='challenge-form'></form>", 5).unwrap_err().to_string(), VERIFICATION);
    assert!(parse("<div>Unexpected response</div>", 5).is_err());
    Ok(())
}
