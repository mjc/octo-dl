//! Bookmarklet helper and retained icon asset.

/// Returns the bookmarklet helper page.
#[must_use]
pub fn bookmarklet_html(
    fallback_origin: &str,
    fallback_host: &str,
    requires_api_key: bool,
) -> String {
    let href = html_escape_attr(&bookmarklet_href(fallback_origin, requires_api_key));
    let staged_href = html_escape_attr(&bookmarklet_href_with_stage(
        fallback_origin,
        requires_api_key,
        true,
    ));
    let fallback_host = html_escape_text(fallback_host);
    let auth_note = if requires_api_key {
        "\n<p>API authentication is enabled; clicking the bookmarklet will prompt for your API key.</p>"
    } else {
        ""
    };
    let mut html = String::from(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>octo-dl bookmarklet</title>
<style>
  body { font-family: system-ui, sans-serif; max-width: 480px; margin: 60px auto; color: #e0e0e0; background: #1a1a2e; }
  h1 { font-size: 1.4rem; }
  p { line-height: 1.5; }
  a.bookmarklet {
    display: inline-block; padding: 10px 20px; margin: 20px 0;
    background: #0f3460; color: #e94560; border-radius: 6px;
    text-decoration: none; font-weight: bold; font-size: 1.1rem;
    border: 2px solid #e94560; cursor: grab;
  }
  a.bookmarklet:hover { background: #16213e; }
  code { background: #16213e; padding: 2px 6px; border-radius: 3px; }
</style>
</head>
<body>
<h1>octo-dl bookmarklet</h1>
<p>Drag this link to your bookmarks bar:</p>
<a class="bookmarklet" href=""#,
    );
    html.push_str(&href);
    html.push_str(
        r#"">Send to octo-dl</a>
<a class="bookmarklet" href=""#,
    );
    html.push_str(&staged_href);
    html.push_str(
        r#"">Stage in octo-dl</a>
<p>Click <strong>Send to octo-dl</strong> to download immediately, or <strong>Stage in octo-dl</strong> to send links into the Link Grabber staging queue.</p>"#,
    );
    html.push_str(auth_note);
    html.push_str(
        r"
<p>Configured to use <code>",
    );
    html.push_str(&fallback_host);
    html.push_str(
        r"</code></p>
</body>
</html>",
    );
    html
}

fn bookmarklet_href(fallback_origin: &str, requires_api_key: bool) -> String {
    bookmarklet_href_with_stage(fallback_origin, requires_api_key, false)
}

fn bookmarklet_href_with_stage(
    fallback_origin: &str,
    requires_api_key: bool,
    staged: bool,
) -> String {
    let auth_prompt = if requires_api_key {
        "var key=window.prompt('Enter octo-dl API key');if(!key){return;}headers['x-api-key']=key;"
    } else {
        ""
    };
    let origin_js = serde_json::to_string(fallback_origin)
        .unwrap_or_else(|_| "\"\"".to_string())
        .replace('%', "%25");
    let body_expr = if staged {
        "JSON.stringify({page:page,fallback:selected,staged:true})"
    } else {
        "JSON.stringify({page:page,fallback:selected})"
    };
    let verb = if staged { "Staged " } else { "Sent " };
    format!(
        "javascript:void(function(){{var page=document.documentElement.outerHTML;var selected=window.getSelection().toString();var h={origin_js};var headers={{'Content-Type':'application/json'}};{auth_prompt}fetch(h+'/api/parse',{{method:'POST',headers:headers,body:{body_expr}}}).then(function(r){{if(!r.ok){{return r.text().then(function(t){{throw new Error('HTTP '+r.status+(t?': '+t:''))}})}}return r.json()}}).then(function(d){{if(d.count>0){{alert('{verb}'+d.count+' URL(s) to octo-dl')}}else{{alert('No URLs found on this page')}}}}).catch(function(e){{alert('Error: '+e)}})}})()"
    )
}

fn escape_html(value: &str, escape_quotes: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if escape_quotes => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn html_escape_attr(value: &str) -> String {
    escape_html(value, true)
}

fn html_escape_text(value: &str) -> String {
    escape_html(value, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::{collection::vec, prelude::*};

    const ICON_SVG: &str = include_str!("assets/icon.svg");

    fn htmlish_string() -> impl Strategy<Value = String> {
        vec(
            prop_oneof![
                Just('&'),
                Just('"'),
                Just('<'),
                Just('>'),
                proptest::char::range(' ', '~')
                    .prop_filter("exclude duplicated special chars", |ch| {
                        !"&\"<>".contains(*ch)
                    }),
            ],
            0..32,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    #[test]
    fn bookmarklet_mentions_fallback_host_and_auth_prompt_when_key_required() {
        let html = bookmarklet_html("https://proxy.host", "proxy.host", true);
        assert!(html.contains("proxy.host"));
        assert!(html.contains("bookmarklet"));
        assert!(html.contains("Send to octo-dl"));
        assert!(html.contains("Stage in octo-dl"));
        assert!(html.contains("staged:true"));
        assert!(html.contains("window.prompt"));
        assert!(html.contains("x-api-key"));
        assert!(html.contains("https://proxy.host"));
        assert!(html.contains("HTTP '+r.status"));
        assert!(!html.contains(r#"href="__BOOKMARKLET_HREF__""#));
        assert!(!html.contains("<code>__FALLBACK_HOST__</code>"));

        let unauthenticated = bookmarklet_html("https://proxy.host", "proxy.host", false);
        assert!(!unauthenticated.contains("window.prompt"));
        assert!(!unauthenticated.contains("x-api-key"));
    }

    #[test]
    fn bookmarklet_href_is_html_attribute_escaped() {
        let html = bookmarklet_html("https://proxy.host", "proxy.host", true);
        let start = html.find(r#"href=""#).expect("href should exist") + r#"href=""#.len();
        let end = html[start..]
            .find('"')
            .map(|offset| start + offset)
            .expect("href attribute should close");
        let href = &html[start..end];

        assert!(href.starts_with("javascript:void"));
        assert!(href.contains("d.count&gt;0"));
        assert!(href.contains("x-api-key"));
        assert!(!href.contains('"'));
        assert!(!href.contains('>'));
    }

    #[test]
    fn icon_svg_is_nonempty() {
        assert!(ICON_SVG.starts_with("<svg "));
    }

    #[test]
    fn bookmarklet_encodes_percent_sequences_and_uses_json_string_escaping() {
        let href = bookmarklet_href("https://evil.example/%22;alert(1)//", false);
        assert!(href.contains(r#"var h="https://evil.example/%2522;alert(1)//";"#));
        assert!(!href.contains("%22"));

        let quoted = bookmarklet_href(r#"https://evil.example/";alert(1)//"#, false);
        assert!(quoted.contains(r#"var h="https://evil.example/\";alert(1)//";"#));
    }

    #[test]
    fn bookmarklet_treats_placeholder_like_input_as_literal_data() {
        let html = bookmarklet_html(
            "https://proxy.host/__FALLBACK_HOST__",
            "__BOOKMARKLET_HREF__",
            false,
        );

        assert!(html.contains("<code>__BOOKMARKLET_HREF__</code>"));
        assert!(html.contains("https://proxy.host/__FALLBACK_HOST__"));
        assert!(!html.contains(r#"href="__BOOKMARKLET_HREF__""#));
        assert!(!html.contains("<code>__FALLBACK_HOST__</code>"));
    }

    proptest! {
        #[test]
        fn html_escape_attr_rewrites_all_raw_html_metacharacters(value in htmlish_string()) {
            let escaped = html_escape_attr(&value);
            let without_entities = escaped
                .replace("&amp;", "")
                .replace("&quot;", "")
                .replace("&lt;", "")
                .replace("&gt;", "");

            prop_assert!(!without_entities.contains('&'));
            prop_assert!(!without_entities.contains('"'));
            prop_assert!(!without_entities.contains('<'));
            prop_assert!(!without_entities.contains('>'));
        }

        #[test]
        fn html_escape_text_rewrites_text_html_metacharacters(value in htmlish_string()) {
            let escaped = html_escape_text(&value);
            let without_entities = escaped
                .replace("&amp;", "")
                .replace("&lt;", "")
                .replace("&gt;", "");

            prop_assert!(!without_entities.contains('&'));
            prop_assert!(!without_entities.contains('<'));
            prop_assert!(!without_entities.contains('>'));
        }

        #[test]
        fn bookmarklet_html_embeds_escaped_inputs_without_placeholders(
            fallback_origin in htmlish_string(),
            fallback_host in htmlish_string(),
            requires_api_key in any::<bool>(),
        ) {
            let html = bookmarklet_html(&fallback_origin, &fallback_host, requires_api_key);
            let escaped_href = html_escape_attr(&bookmarklet_href(&fallback_origin, requires_api_key));
            let escaped_host = html_escape_text(&fallback_host);
            let expected_href = format!(r#"href="{escaped_href}""#);
            let expected_host = format!("<p>Configured to use <code>{escaped_host}</code></p>");

            prop_assert!(html.contains(&expected_href));
            prop_assert!(html.contains(&expected_host));
            prop_assert!(!html.contains(r#"href="__BOOKMARKLET_HREF__""#));
            prop_assert!(!html.contains("<code>__FALLBACK_HOST__</code>"));
        }
    }
}
