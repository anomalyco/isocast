//! WebKitGTK 6's view is a GtkWidget on GTK 4.8 too. Only expose that
//! parent: the generated high-level wrapper also names GTK 4.10's
//! Accessible interface. Keep ownership, signals and the main loop in GLib.

use std::ffi::{CStr, CString, c_int};
use std::os::fd::IntoRawFd;
use std::ptr;

use gtk4::glib::translate::{ToGlibPtr, from_glib, from_glib_full};
use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use webkit6_sys as wk;

use super::{FileScope, LOCAL_SCHEME_C, NavPolicy, ScopeError};

// Exported by libgio-2.0 on Unix (already linked through gio-sys; gtk-rs moved
// its Rust wrapper into a separate gio-unix crate).
unsafe extern "C" {
    fn g_unix_input_stream_new(
        fd: c_int,
        close_fd: glib::ffi::gboolean,
    ) -> *mut gio::ffi::GInputStream;
}

glib::wrapper! {
    pub(super) struct WebView(Object<wk::WebKitWebView, wk::WebKitWebViewClass>)
        @extends gtk4::Widget;

    match fn {
        type_ => || wk::webkit_web_view_get_type(),
    }
}

glib::wrapper! {
    pub(super) struct WebContext(Object<wk::WebKitWebContext, wk::WebKitWebContextClass>);

    match fn {
        type_ => || wk::webkit_web_context_get_type(),
    }
}

glib::wrapper! {
    pub(super) struct NetworkSession(Object<wk::WebKitNetworkSession, wk::WebKitNetworkSessionClass>);

    match fn {
        type_ => || wk::webkit_network_session_get_type(),
    }
}

impl WebView {
    pub(super) fn new(css: &str, file_scope: Option<FileScope>, nav_policy: NavPolicy) -> Self {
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
        // Create a dedicated context (WebKitGTK 6 enables the bubblewrap
        // sandbox on every new WebKitWebContext) and register `isocast-file:`
        // before building the view so the web process receives the scheme and
        // its security policies at launch.
        // SAFETY: GTK is initialized on this thread; WebKit transfers full
        // ownership of the returned context.
        let raw_context = unsafe { wk::webkit_web_context_new() };
        assert!(!raw_context.is_null(), "webkit_web_context_new");
        if let Some(scope) = file_scope {
            // SAFETY: `raw_context` is a live `WebKitWebContext` on this thread.
            unsafe { register_local_scheme(raw_context, scope) };
        }
        // SAFETY: `raw_context` is a non-null, newly owned `WebKitWebContext`.
        let context: WebContext = unsafe { from_glib_full(raw_context) };
        // Give each helper process an ephemeral network session so concurrent
        // browser sources do not share cookies/storage or race on one store.
        // SAFETY: GTK is initialized on this thread; WebKit transfers full
        // ownership of the returned session when non-null.
        let raw_session = unsafe { wk::webkit_network_session_new_ephemeral() };
        let mut builder = glib::Object::builder::<Self>()
            .property("web-context", context)
            .property("website-policies", policies);
        if !raw_session.is_null() {
            // SAFETY: `raw_session` is a non-null, newly owned `WebKitNetworkSession`.
            let session: NetworkSession = unsafe { from_glib_full(raw_session) };
            builder = builder.property("network-session", session);
        }
        let view = builder.build();
        // Dismiss JS dialogs and cancel HTTP auth prompts so a page cannot
        // stall waiting on an invisible dialog on the headless display.
        view.connect_local("script-dialog", false, |_| Some(true.to_value()));
        view.connect_local("authenticate", false, |args| {
            if let Some(request) = args.get(1).and_then(|v| v.get::<glib::Object>().ok()) {
                // SAFETY: parameter 1 of `WebKitWebView::authenticate` is a
                // live `WebKitAuthenticationRequest`.
                unsafe {
                    wk::webkit_authentication_request_cancel(request.as_ptr().cast());
                }
            }
            Some(true.to_value())
        });
        view.connect_local("decide-policy", false, move |args| {
            let Some(decision) = args.get(1).and_then(|v| v.get::<glib::Object>().ok()) else {
                return Some(false.to_value());
            };
            let Some(kind) = args
                .get(2)
                .and_then(glib::EnumValue::from_value)
                .map(|(_, value)| value.value())
            else {
                return Some(false.to_value());
            };
            match kind {
                wk::WEBKIT_POLICY_DECISION_TYPE_NEW_WINDOW_ACTION => {
                    // SAFETY: parameter 1 of `decide-policy` is a live
                    // `WebKitPolicyDecision`.
                    unsafe { wk::webkit_policy_decision_ignore(decision.as_ptr().cast()) };
                    Some(true.to_value())
                }
                wk::WEBKIT_POLICY_DECISION_TYPE_NAVIGATION_ACTION => {
                    // SAFETY: for `NAVIGATION_ACTION`, parameter 1 is a live
                    // `WebKitNavigationPolicyDecision`; the action, request and
                    // URI string are borrowed for the duration of this call.
                    let allowed = unsafe {
                        let action = wk::webkit_navigation_policy_decision_get_navigation_action(
                            decision.as_ptr().cast(),
                        );
                        let request = if action.is_null() {
                            ptr::null_mut()
                        } else {
                            wk::webkit_navigation_action_get_request(action)
                        };
                        let uri = if request.is_null() {
                            ptr::null()
                        } else {
                            wk::webkit_uri_request_get_uri(request)
                        };
                        !uri.is_null()
                            && CStr::from_ptr(uri)
                                .to_str()
                                .is_ok_and(|uri| nav_policy.allows(uri))
                    };
                    if allowed {
                        Some(false.to_value())
                    } else {
                        // SAFETY: `decision` is a live `WebKitPolicyDecision`.
                        unsafe { wk::webkit_policy_decision_ignore(decision.as_ptr().cast()) };
                        Some(true.to_value())
                    }
                }
                _ => Some(false.to_value()),
            }
        });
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
            // Local files are served exclusively through the scoped
            // `isocast-file:` scheme, never through unscoped `file://`.
            wk::webkit_settings_set_allow_file_access_from_file_urls(settings, glib::ffi::GFALSE);
            wk::webkit_settings_set_allow_universal_access_from_file_urls(
                settings,
                glib::ffi::GFALSE,
            );
            wk::webkit_settings_set_allow_top_navigation_to_data_urls(settings, glib::ffi::GFALSE);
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
                if let Some(arg) = args.get(1)
                    && let Ok(value) = arg.get::<javascriptcore6::Value>()
                    && value.is_string()
                {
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
            let reason = args
                .get(1)
                .and_then(glib::EnumValue::from_value)
                .map(|(_, value)| value.value());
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
            if args
                .get(1)
                .and_then(glib::EnumValue::from_value)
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
        // SAFETY: empty static HTML and the `about:blank` base URI are valid
        // input (and match `decide-policy`'s explicit `about:blank` allow).
        unsafe {
            wk::webkit_web_view_load_html(self.as_ptr(), c"".as_ptr(), c"about:blank".as_ptr())
        }
    }

    pub(super) fn is_loading(&self) -> bool {
        // SAFETY: self holds a live WebKitWebView on the GTK thread.
        unsafe { from_glib(wk::webkit_web_view_is_loading(self.as_ptr())) }
    }

    pub(super) fn snapshot<F: FnOnce(Result<gdk::Texture, String>) + 'static>(&self, done: F) {
        unsafe extern "C" fn finish<F: FnOnce(Result<gdk::Texture, String>)>(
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
                done(if !error.is_null() {
                    if !texture.is_null() {
                        let _: gdk::Texture = from_glib_full(texture);
                    }
                    let err: glib::Error = from_glib_full(error);
                    Err(err.to_string())
                } else if texture.is_null() {
                    Err("WebKit returned a null snapshot".to_string())
                } else {
                    Ok(from_glib_full(texture))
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

/// Register the confined `isocast-file:` scheme on `context` before any view
/// or web process is created from it.
unsafe fn register_local_scheme(context: *mut wk::WebKitWebContext, scope: FileScope) {
    let scheme = LOCAL_SCHEME_C.as_ptr();
    // SAFETY: `context` is a live `WebKitWebContext` and `scheme` is a static
    // NUL-terminated ASCII name. The security manager is owned by `context`
    // (transfer none). Mark the scheme secure (for `AudioWorklet` / secure
    // contexts), CORS-enabled (required for custom-scheme loads in newer
    // WebKitGTK; responses omit `Access-Control-Allow-Origin` so cross-origin
    // reads stay blocked) and display-isolated (remote pages cannot embed it).
    // Do not mark it `local`, which would gate sibling `fetch()` on
    // `allow-file-access-from-file-urls`.
    unsafe {
        let security = wk::webkit_web_context_get_security_manager(context);
        if !security.is_null() {
            wk::webkit_security_manager_register_uri_scheme_as_secure(security, scheme);
            wk::webkit_security_manager_register_uri_scheme_as_cors_enabled(security, scheme);
            wk::webkit_security_manager_register_uri_scheme_as_display_isolated(security, scheme);
        }
        wk::webkit_web_context_register_uri_scheme(
            context,
            scheme,
            Some(handle_local_scheme),
            Box::into_raw(Box::new(scope)).cast(),
            Some(drop_local_scheme),
        );
    }
}

unsafe extern "C" fn drop_local_scheme(data: glib::ffi::gpointer) {
    if !data.is_null() {
        // SAFETY: `data` came from `Box::into_raw` in `register_local_scheme`,
        // and WebKit invokes the destroy callback at most once.
        unsafe { drop(Box::from_raw(data.cast::<FileScope>())) };
    }
}

unsafe extern "C" fn handle_local_scheme(
    request: *mut wk::WebKitURISchemeRequest,
    data: glib::ffi::gpointer,
) {
    if request.is_null() || data.is_null() {
        return;
    }
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `data` points to the `FileScope` kept alive until
        // `drop_local_scheme` runs. `request` is live for this callback, and
        // the returned method and URI strings are borrowed from `request`.
        let (scope, method, uri) = unsafe {
            let scope = &*data.cast::<FileScope>();
            let method_ptr = wk::webkit_uri_scheme_request_get_http_method(request);
            let method = if method_ptr.is_null() {
                ""
            } else {
                CStr::from_ptr(method_ptr).to_str().unwrap_or("INVALID")
            };
            let uri_ptr = wk::webkit_uri_scheme_request_get_uri(request);
            let uri = if uri_ptr.is_null() {
                None
            } else {
                CStr::from_ptr(uri_ptr).to_str().ok()
            };
            (scope, method, uri)
        };
        let is_head = method.eq_ignore_ascii_case("HEAD");
        if !method.is_empty() && !method.eq_ignore_ascii_case("GET") && !is_head {
            return Err(ScopeError::UnsupportedMethod);
        }
        let uri = uri.ok_or(ScopeError::InvalidUri)?;
        scope.open_uri(uri).map(|opened| (opened, is_head))
    }));
    match outcome {
        Ok(Ok((opened, is_head))) => {
            let len = i64::try_from(opened.len).unwrap_or(-1);
            let mime = CString::new(opened.mime).expect("static MIME type has no NUL");
            // SAFETY: `request` is live and `mime` stays alive across the call.
            // For `HEAD`, an empty memory stream sends headers without a body.
            // For `GET`, `g_unix_input_stream_new` owns `fd` (`close_fd =
            // GTRUE`) when non-null, streaming the already-verified regular
            // file without reopening by path. `finish` retains `stream`, so we
            // release our reference immediately after.
            unsafe {
                let stream = if is_head {
                    drop(opened.file);
                    gio::ffi::g_memory_input_stream_new()
                } else {
                    let fd = opened.file.into_raw_fd();
                    let stream = g_unix_input_stream_new(fd, glib::ffi::GTRUE);
                    if stream.is_null() {
                        libc::close(fd);
                    }
                    stream
                };
                if stream.is_null() {
                    finish_scheme_error(
                        request,
                        gio::ffi::G_IO_ERROR_FAILED,
                        "could not create input stream",
                    );
                    return;
                }
                wk::webkit_uri_scheme_request_finish(request, stream, len, mime.as_ptr());
                glib::gobject_ffi::g_object_unref(stream.cast());
            }
        }
        Ok(Err(err)) => {
            let (code, message) = match &err {
                ScopeError::InvalidUri => (gio::ffi::G_IO_ERROR_INVALID_ARGUMENT, "invalid URI"),
                ScopeError::Forbidden => (gio::ffi::G_IO_ERROR_PERMISSION_DENIED, "access denied"),
                ScopeError::NotFound => (gio::ffi::G_IO_ERROR_NOT_FOUND, "file not found"),
                ScopeError::NotRegularFile => {
                    (gio::ffi::G_IO_ERROR_NOT_REGULAR_FILE, "not a regular file")
                }
                ScopeError::UnsupportedMethod => {
                    (gio::ffi::G_IO_ERROR_NOT_SUPPORTED, "method not allowed")
                }
                ScopeError::Io(detail) => (gio::ffi::G_IO_ERROR_FAILED, detail.as_str()),
            };
            // SAFETY: `request` is live for this callback.
            unsafe { finish_scheme_error(request, code, message) };
        }
        Err(_) => {
            // SAFETY: `request` is live for this callback.
            unsafe {
                finish_scheme_error(
                    request,
                    gio::ffi::G_IO_ERROR_FAILED,
                    "local file request failed",
                );
            }
        }
    }
}

unsafe fn finish_scheme_error(
    request: *mut wk::WebKitURISchemeRequest,
    code: c_int,
    message: &str,
) {
    let msg = CString::new(message.replace('\0', " ")).expect("NUL bytes removed");
    // SAFETY: `request` is live, `msg` is NUL-terminated for this call, and
    // `webkit_uri_scheme_request_finish_error` borrows `error` without taking
    // ownership, so we free it right after.
    unsafe {
        let error =
            glib::ffi::g_error_new_literal(gio::ffi::g_io_error_quark(), code, msg.as_ptr());
        if !error.is_null() {
            wk::webkit_uri_scheme_request_finish_error(request, error);
            glib::ffi::g_error_free(error);
        }
    }
}
