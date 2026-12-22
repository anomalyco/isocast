//! WebKitGTK 6's view is a GtkWidget on GTK 4.8 too. Only expose that
//! parent: the generated high-level wrapper also names GTK 4.10's
//! Accessible interface. Keep ownership, signals and the main loop in GLib.

use std::ptr;

use gtk4::glib::translate::{ToGlibPtr, from_glib, from_glib_full};
use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use webkit6_sys as wk;

glib::wrapper! {
    pub(super) struct WebView(Object<wk::WebKitWebView, wk::WebKitWebViewClass>)
        @extends gtk4::Widget;

    match fn {
        type_ => || wk::webkit_web_view_get_type(),
    }
}

impl WebView {
    pub(super) fn new(css: &str) -> Self {
        // Without an explicit autoplay policy, Web Audio stays interrupted
        // on an offscreen page even when media doesn't require a gesture.
        // SAFETY: the getters return WebKit's registered GLib types.
        let autoplay =
            glib::EnumClass::with_type(unsafe { from_glib(wk::webkit_autoplay_policy_get_type()) })
                .and_then(|policy| policy.to_value(wk::WEBKIT_AUTOPLAY_ALLOW))
                .expect("WebKitAutoplayPolicy::Allow");
        // SAFETY: this is the WebKitWebsitePolicies object type.
        let policies = glib::Object::builder_with_type(unsafe {
            from_glib(wk::webkit_website_policies_get_type())
        })
        .property("autoplay", autoplay)
        .build();
        let view: Self = glib::Object::builder()
            .property("website-policies", policies)
            .build();
        let transparent = gdk::RGBA::new(0.0, 0.0, 0.0, 0.0);
        // SAFETY: GTK is initialized on this thread. The view owns its
        // settings and content manager; WebKit copies the color and CSS,
        // and retains the style sheet when added.
        unsafe {
            wk::webkit_web_view_set_background_color(view.as_ptr(), transparent.to_glib_none().0);
            let settings = wk::webkit_web_view_get_settings(view.as_ptr());
            wk::webkit_settings_set_hardware_acceleration_policy(
                settings,
                wk::WEBKIT_HARDWARE_ACCELERATION_POLICY_NEVER,
            );
            wk::webkit_settings_set_media_playback_requires_user_gesture(
                settings,
                glib::ffi::GFALSE,
            );
            wk::webkit_settings_set_allow_file_access_from_file_urls(settings, glib::ffi::GTRUE);
            if !css.trim().is_empty() {
                let sheet = wk::webkit_user_style_sheet_new(
                    css.to_glib_none().0,
                    wk::WEBKIT_USER_CONTENT_INJECT_TOP_FRAME,
                    wk::WEBKIT_USER_STYLE_LEVEL_USER,
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                wk::webkit_user_content_manager_add_style_sheet(
                    wk::webkit_web_view_get_user_content_manager(view.as_ptr()),
                    sheet,
                );
                wk::webkit_user_style_sheet_unref(sheet);
            }
        }
        view
    }

    pub(super) fn receive_messages(
        &self,
        name: &str,
        script: Option<&str>,
        receive: impl Fn(&str) + 'static,
    ) -> bool {
        let manager: glib::Object = self.property("user-content-manager");
        manager.connect_local(
            &format!("script-message-received::{name}"),
            false,
            move |args| {
                if let Ok(value) = args[1].get::<javascriptcore6::Value>() {
                    receive(&value.to_str());
                }
                None
            },
        );
        // SAFETY: the view retains its manager, which in turn holds the
        // script after add_script. Null lists mean all URLs in the top frame.
        unsafe {
            let content = wk::webkit_web_view_get_user_content_manager(self.as_ptr());
            if wk::webkit_user_content_manager_register_script_message_handler(
                content,
                name.to_glib_none().0,
                ptr::null(),
            ) == glib::ffi::GFALSE
            {
                return false;
            }
            let Some(script) = script else {
                return true;
            };
            let script = wk::webkit_user_script_new(
                script.to_glib_none().0,
                wk::WEBKIT_USER_CONTENT_INJECT_TOP_FRAME,
                wk::WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            wk::webkit_user_content_manager_add_script(content, script);
            wk::webkit_user_script_unref(script);
        }
        true
    }

    pub(super) fn on_termination(&self, notify: impl Fn(&str) + 'static) {
        self.connect_local("web-process-terminated", false, move |args| {
            let reason = glib::EnumValue::from_value(&args[1]).map(|(_, value)| value.value());
            notify(match reason {
                Some(wk::WEBKIT_WEB_PROCESS_CRASHED) => "crashed",
                Some(wk::WEBKIT_WEB_PROCESS_EXCEEDED_MEMORY_LIMIT) => {
                    "exceeded WebKit's memory limit"
                }
                _ => "was terminated",
            });
            None
        });
    }

    pub(super) fn on_load_started(&self, notify: impl Fn() + 'static) {
        self.connect_local("load-changed", false, move |args| {
            if glib::EnumValue::from_value(&args[1])
                .is_some_and(|(_, value)| value.value() == wk::WEBKIT_LOAD_STARTED)
            {
                notify();
            }
            None
        });
    }

    pub(super) fn load_uri(&self, uri: &str) {
        // SAFETY: WebKit copies the borrowed, NUL-terminated URI.
        unsafe { wk::webkit_web_view_load_uri(self.as_ptr(), uri.to_glib_none().0) }
    }

    pub(super) fn reload_bypass_cache(&self) {
        // SAFETY: self holds a live WebKitWebView on the GTK thread.
        unsafe { wk::webkit_web_view_reload_bypass_cache(self.as_ptr()) }
    }

    pub(super) fn clear(&self) {
        // SAFETY: empty static HTML and no base URI are valid input.
        unsafe { wk::webkit_web_view_load_html(self.as_ptr(), c"".as_ptr(), ptr::null()) }
    }

    pub(super) fn is_loading(&self) -> bool {
        // SAFETY: self holds a live WebKitWebView on the GTK thread.
        unsafe { from_glib(wk::webkit_web_view_is_loading(self.as_ptr())) }
    }

    pub(super) fn snapshot<F: FnOnce(Result<gdk::Texture, glib::Error>) + 'static>(&self, done: F) {
        unsafe extern "C" fn finish<F: FnOnce(Result<gdk::Texture, glib::Error>)>(
            source: *mut glib::gobject_ffi::GObject,
            result: *mut gio::ffi::GAsyncResult,
            data: glib::ffi::gpointer,
        ) {
            // SAFETY: the single completion owns the callback passed below.
            // WebKit keeps the source view and result alive for this call and
            // transfers ownership of either the texture or the error.
            unsafe {
                let done = Box::from_raw(data.cast::<F>());
                let mut error = ptr::null_mut();
                let texture =
                    wk::webkit_web_view_get_snapshot_finish(source.cast(), result, &mut error);
                done(if error.is_null() {
                    Ok(from_glib_full(texture))
                } else {
                    Err(from_glib_full(error))
                });
            }
        }

        // SAFETY: GAsyncReadyCallback is invoked once on the initiating
        // main context. F and all captured data live until then.
        unsafe {
            wk::webkit_web_view_get_snapshot(
                self.as_ptr(),
                wk::WEBKIT_SNAPSHOT_REGION_VISIBLE,
                wk::WEBKIT_SNAPSHOT_OPTIONS_TRANSPARENT_BACKGROUND,
                ptr::null_mut(),
                Some(finish::<F>),
                Box::into_raw(Box::new(done)).cast(),
            );
        }
    }
}
