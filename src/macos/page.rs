use objc2::{msg_send, sel};
use objc2_web_kit::WKWebView;

/// Ending says whether WebKit took the request to end a page.
pub enum Ending {
    Ended,
    Unsupported,
}

/// end closes the page behind a web view at once, whoever still holds the view itself.
pub fn end(view: &WKWebView) -> Ending {
    if !view.class().responds_to(sel!(_close)) {
        return Ending::Unsupported;
    }
    // SAFETY: the class answers `_close`, which takes no argument and returns nothing, and a
    // reference to a WKWebView exists only on the main thread.
    let () = unsafe { msg_send![view, _close] };
    Ending::Ended
}
