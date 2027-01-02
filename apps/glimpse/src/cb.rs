//! The GTK panel's side of the `cb` provider (`nyx_glimpse::clips`).

use gtk::{glib, prelude::*};
pub use nyx_glimpse::clips::*;

/// Acts on a row. Pasting hides Glimpse first so the paste reaches the window under it.
pub fn activate(cb: &Cb, how: How, window: &gtk::ApplicationWindow, status: &gtk::Label) {
    let cb = cb.clone();
    if !matches!(cb, Cb::Entry { .. }) {
        if cb == Cb::Unavailable {
            status.set_text("No clipboard service found (Omarchy Clipboard or Nyx Clipboard)");
        }
        return;
    }
    if hides_first(how) {
        window.set_visible(false);
    }
    let (window, status) = (window.clone(), status.clone());
    glib::spawn_future_local(async move {
        match perform(&cb, how).await {
            Ok(m) => {
                if matches!(how, How::Pin | How::Delete) {
                    status.set_text(m);
                    crate::ui::rerun_search();
                }
            }
            Err(e) => {
                status.set_text(&e);
                window.present();
            }
        }
    });
}
