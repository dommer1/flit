//! A pasted HTML signature.
//!
//! SECURITY: this is foreign HTML that ends up in the compose window and in
//! outgoing mail. It goes through the same sanitizer as message bodies, and
//! the webview only ever shows it as a `build_srcdoc` document inside a
//! sandboxed iframe.

use std::collections::HashMap;

use sqlx::SqlitePool;

use crate::mail::{remote, sanitize};
use crate::models::SignaturePreview;

/// The form a pasted signature is stored, edited around and sent in.
pub fn clean(html: &str) -> String {
    sanitize::sanitize_fragment(html, &[]).trim().to_string()
}

/// What the preview frame shows. Remote images (a hosted logo) stay blocked
/// unless the user asked for them.
pub async fn preview(pool: &SqlitePool, html: &str, load_images: bool) -> SignaturePreview {
    let html = clean(html);
    let images = if load_images {
        remote::load_images(pool, &sanitize::remote_image_urls(&html)).await
    } else {
        HashMap::new()
    };
    let body = sanitize::build_srcdoc(&html, &[], &images, false, None);
    SignaturePreview {
        html,
        srcdoc: body.html,
        blocked_images: body.blocked_remote,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_pool;

    const PASTED: &str = concat!(
        "<html><head><title>sig</title><style>td{color:red}</style></head><body>\n",
        "<table cellpadding=\"4\"><tr><td style=\"color:#0a7;font-family:Georgia\">",
        "<img src=\"https://img.shop.zz/logo.png\" width=\"80\" onerror=\"alert(1)\">",
        "<a href=\"https://example.com\">Example</a>",
        "</td></tr></table><script>alert(1)</script>\n</body></html>"
    );

    #[test]
    fn cleaning_keeps_the_layout_and_drops_what_can_run() {
        let html = clean(PASTED);

        assert!(html.starts_with("<table cellpadding=\"4\">"), "{html}");
        assert!(html.ends_with("</table>"), "{html}");
        assert!(html.contains("color:#0a7"), "{html}");
        assert!(html.contains("font-family:Georgia"), "{html}");
        // The recipient loads the logo from where it lives.
        assert!(
            html.contains("src=\"https://img.shop.zz/logo.png\""),
            "{html}"
        );
        for gone in ["script", "onerror", "alert", "<style", "<title", ">sig<"] {
            assert!(!html.contains(gone), "{gone} survived: {html}");
        }
    }

    #[test]
    fn cleaning_twice_changes_nothing() {
        let once = clean(PASTED);
        assert_eq!(clean(&once), once);
    }

    #[test]
    fn a_reopened_draft_keeps_the_wrapper_the_editor_looks_for() {
        // A server draft passes the sanitizer again on its way back; without
        // the class the editor (htmlSignature.ts) would flatten the block.
        let draft = format!(
            "<p>hi</p><div class=\"flit-signature\">{}</div>",
            clean(PASTED)
        );

        assert_eq!(clean(&draft), draft);
    }

    #[tokio::test]
    async fn a_preview_is_locked_down_and_leaves_the_logo_blocked() {
        let pool = test_pool().await;

        let shown = preview(&pool, PASTED, false).await;

        assert_eq!(shown.html, clean(PASTED));
        assert_eq!(shown.blocked_images, 1);
        assert!(
            shown.srcdoc.contains("default-src 'none'"),
            "{}",
            shown.srcdoc
        );
        assert!(!shown.srcdoc.contains("<script"), "{}", shown.srcdoc);
    }

    #[tokio::test]
    async fn asking_for_the_images_inlines_them() {
        let pool = test_pool().await;
        // Already cached, so nothing has to leave the machine.
        sqlx::query(
            "INSERT INTO remote_images (url, content_type, data, fetched_at)
             VALUES ('https://img.shop.zz/logo.png', 'image/png', x'89504E47',
                     CAST(strftime('%s', 'now') AS INTEGER))",
        )
        .execute(&pool)
        .await
        .unwrap();

        let shown = preview(&pool, PASTED, true).await;

        assert_eq!(shown.blocked_images, 0);
        assert!(
            shown.srcdoc.contains("data:image/png;base64,"),
            "{}",
            shown.srcdoc
        );
        // What is stored and sent still points at the logo's own address.
        assert!(shown.html.contains("https://img.shop.zz/logo.png"));
    }
}
