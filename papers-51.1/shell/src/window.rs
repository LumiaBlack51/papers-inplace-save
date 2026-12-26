use crate::deps::*;

use std::cell::Cell;
use std::path::PathBuf;

use glib::UserDirectory;
use glib::closure_local;
use gtk::TextDirection;

use futures::{FutureExt, future::LocalBoxFuture};
use papers_document::{DocumentMode, LinkAction, LinkActionType, LinkDest};
use papers_view::JobLoad;
use papers_view::JobPriority;
use papers_view::SizingMode;

use crate::application::spawn;
use crate::config::PROFILE;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum WindowRunMode {
    #[default]
    StartView,
    Normal,
    Fullscreen,
    Presentation,
    LoaderView,
    ErrorView,
    PasswordView,
}

mod imp {
    use super::*;

    // Keep the revision the user was asked about across the dialog,
    // any remote download and the asynchronous document load.
    #[derive(Clone)]
    struct ReloadRequest {
        monitor: PpsFileMonitor,
        generation: u64,
        document: Document,
        revision: u64,
    }

    #[derive(Default, Debug, CompositeTemplate)]
    #[template(resource = "/org/gnome/papers/ui/window.ui")]
    pub struct PpsWindow {
        // stack and views inside it
        #[template_child]
        pub(super) stack: TemplateChild<adw::ViewStack>,
        #[template_child]
        pub(super) loader_view: TemplateChild<PpsLoaderView>,
        #[template_child]
        pub(super) error_page: TemplateChild<adw::StatusPage>,
        #[template_child]
        pub(super) password_view: TemplateChild<PpsPasswordView>,
        #[template_child]
        pub(super) document_view: TemplateChild<PpsDocumentView>,
        #[template_child]
        pub(super) presentation: TemplateChild<papers_view::ViewPresentation>,
        #[template_child]
        pub(super) settings: TemplateChild<gio::Settings>,
        #[template_child]
        pub(super) default_settings: TemplateChild<gio::Settings>,
        #[template_child]
        pub(super) toast_overlay: TemplateChild<adw::ToastOverlay>,
        #[template_child]
        pub(super) error_alert: TemplateChild<adw::AlertDialog>,

        pub(super) mode: Cell<WindowRunMode>,

        pub(super) display_name: RefCell<String>,
        pub(super) edit_name: RefCell<String>,
        pub(super) metadata: RefCell<Option<papers_view::Metadata>>,

        pub(super) dest: RefCell<Option<papers_document::LinkDest>>,

        pub(super) monitor: RefCell<Option<PpsFileMonitor>>,

        // Loaders
        pub(super) local_path: RefCell<Option<PathBuf>>,
        pub(super) file: RefCell<Option<gio::File>>,

        // Job
        pub(super) load_job: RefCell<Option<papers_view::JobLoad>>,
        pub(super) load_job_handler: RefCell<Option<glib::SignalHandlerId>>,
        reload_dialog_open: Cell<bool>,
        reload_task: RefCell<Option<glib::JoinHandle<()>>>,
        pub(super) reload_job: RefCell<Option<papers_view::JobLoad>>,
        pub(super) reload_job_handler: RefCell<Option<glib::SignalHandlerId>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PpsWindow {
        const NAME: &'static str = "PpsWindow";
        type Type = super::PpsWindow;
        type ParentType = adw::ApplicationWindow;

        fn class_init(klass: &mut Self::Class) {
            // for drop target support
            gdk::FileList::ensure_type();

            papers_view::ViewPresentation::ensure_type();
            PpsPasswordView::ensure_type();
            PpsLoaderView::ensure_type();

            klass.bind_template();
            klass.bind_template_callbacks();
        }

        fn instance_init(obj: &InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for PpsWindow {
        fn constructed(&self) {
            self.parent_constructed();

            #[allow(clippy::const_is_empty)]
            if !PROFILE.is_empty() {
                self.obj().add_css_class("devel");
            }

            self.setup_actions();

            self.obj()
                .change_action_state("night-mode", &self.settings.boolean("night-mode").into());
        }

        fn dispose(&self) {
            self.default_settings.apply();
            self.clear_local_uri();
        }
    }

    impl WidgetImpl for PpsWindow {}

    impl WindowImpl for PpsWindow {
        fn close_request(&self) -> glib::Propagation {
            if self.document_view.close_handled() == glib::Propagation::Stop {
                return glib::Propagation::Stop;
            }

            self.parent_close_request()
        }
    }

    impl ApplicationWindowImpl for PpsWindow {}

    impl AdwApplicationWindowImpl for PpsWindow {}

    impl PpsWindow {
        // field getter
        fn load_job(&self) -> Option<JobLoad> {
            self.load_job.borrow().clone()
        }

        fn clear_local_uri(&self) {
            if let Some(path) = self.local_path.take() {
                std::fs::remove_file(path).expect("failed to remove temp file");
            }
        }

        fn clear_load_job(&self) {
            if let Some(job) = self.load_job.take() {
                if !job.is_finished() {
                    job.cancel();
                }

                if let Some(id) = self.load_job_handler.take() {
                    job.disconnect(id);
                }
            }
        }

        fn clear_reload_job(&self) {
            // A previous notification may still be queued or downloading.
            if let Some(task) = self.reload_task.take() {
                task.abort();
            }
            if let Some(job) = self.reload_job.take() {
                if !job.is_finished() {
                    job.cancel();
                }

                if let Some(id) = self.reload_job_handler.take() {
                    job.disconnect(id);
                }
            }
        }

        pub(super) fn suspend_file_monitor(
            &self,
            file: &gio::File,
        ) -> Option<crate::file_monitor::FileMonitorGuard> {
            let monitor = self.monitor.borrow().clone()?;
            if !gio::File::for_uri(&monitor.uri()).equal(file) {
                return None;
            }

            let guard = monitor.suspend();
            self.clear_reload_job();
            Some(guard)
        }

        fn set_mode(&self, mode: WindowRunMode) {
            if self.mode.get() == mode {
                return;
            }

            self.mode.set(mode);

            let stack = self.stack.clone();

            match mode {
                WindowRunMode::Normal => stack.set_visible_child_name("document"),
                WindowRunMode::PasswordView => stack.set_visible_child_name("password"),
                WindowRunMode::StartView => stack.set_visible_child_name("start"),
                WindowRunMode::LoaderView => stack.set_visible_child_name("loader"),
                WindowRunMode::ErrorView => stack.set_visible_child_name("error"),
                WindowRunMode::Presentation => stack.set_visible_child_name("presentation"),
                WindowRunMode::Fullscreen => stack.set_visible_child_name("document"),
            }
        }

        pub(super) fn open_copy(
            &self,
            metadata: Option<&papers_view::Metadata>,
            dest: Option<&LinkDest>,
            display_name: &str,
            edit_name: &str,
        ) {
            let win = super::PpsWindow::new();
            let imp = win.imp();
            let document = self.document_view.model().document().unwrap();
            let file = self.file.borrow().clone().unwrap();

            // Both views save to the original and must suppress notifications
            // from either view's writes. Only the loader owns the cache path.
            imp.file.replace(Some(file.clone()));
            imp.monitor.replace(self.monitor.borrow().clone());
            imp.document_view.set_filenames(display_name, edit_name);
            imp.document_view.open_document(
                &document,
                &file,
                metadata,
                dest,
                WindowRunMode::Normal,
            );
            imp.set_mode(WindowRunMode::Normal);

            win.set_default_size(self.obj().width(), self.obj().height());
            win.present();
        }

        fn confirm_reload(&self, request: ReloadRequest, secondary_text: String) {
            let secondary_text_command =
                gettext("If you reload the document, changes will be permanently lost.");
            let text = gettext("File changed outside Document Viewer. Reload document?");

            let dialog = adw::AlertDialog::builder()
                .body(format!("{secondary_text} {secondary_text_command}"))
                .heading(text)
                .default_response("yes")
                .build();

            dialog.add_responses(&[("no", &gettext("_No")), ("yes", &gettext("_Reload"))]);

            dialog.set_response_appearance("yes", adw::ResponseAppearance::Destructive);

            dialog.connect_response(
                None,
                glib::clone!(
                    #[weak(rename_to = obj)]
                    self,
                    move |_, response| {
                        obj.reload_dialog_open.set(false);
                        if response == "yes" {
                            obj.queue_reload(request.clone());
                        }
                    }
                ),
            );

            self.reload_dialog_open.set(true);
            dialog.present(Some(self.obj().as_ref()));
        }

        fn run_presentation(&self) {
            let model = self.document_view.model();

            let Some(document) = model.document() else {
                return;
            };

            if let Some(state) = self.obj().action_state("fullscreen")
                && state.get::<bool>().unwrap_or_default()
            {
                self.obj().change_action_state("fullscreen", &false.into());
            }

            self.obj()
                .lookup_action("fullscreen")
                .and_downcast::<gio::SimpleAction>()
                .unwrap()
                .set_enabled(false);

            let page = model.page();
            let rotation = model.rotation();
            let inverted_colors = model.is_inverted_colors();

            self.presentation.set_document(Some(&document));
            self.presentation.set_current_page(page as u32);
            self.presentation.set_rotation(rotation);
            self.presentation.set_inverted_colors(inverted_colors);

            // FIXME: handle external link
            // FIXME: set metadata
            // FIXME: rotate shortcut

            self.set_mode(WindowRunMode::Presentation);
            self.presentation.grab_focus();

            self.obj().fullscreen();
        }

        fn stop_presentation(&self) {
            let page = self.presentation.current_page();
            let rotation = self.presentation.rotation();

            let model = self.document_view.model();

            model.set_page(page as i32);
            model.set_rotation(rotation as i32);

            self.obj()
                .lookup_action("fullscreen")
                .and_downcast::<gio::SimpleAction>()
                .unwrap()
                .set_enabled(true);

            self.presentation
                .set_document(papers_document::Document::NONE);
            self.set_mode(WindowRunMode::Normal);
            self.obj().unfullscreen();
        }

        // Actions
        fn cmd_presentation(&self) {
            if self.mode.get() == WindowRunMode::Presentation {
                // We don't exit presentation when action is toggled because it
                // conflicts with some remote controls. The behaviour is also
                // consistent with libreoffice and other presentation tools.
                // See https://bugzilla.gnome.org/show_bug.cgi?id=556162
                return;
            }

            self.run_presentation();
        }

        fn cmd_escape(&self) {
            if self.mode.get() == WindowRunMode::Presentation {
                self.stop_presentation();

                // FIXME: update the metadata
                return;
            }

            self.document_view
                .activate_action("doc.escape", None)
                .unwrap();
        }

        fn setup_actions(&self) {
            let actions = [
                gio::ActionEntryBuilder::new("open")
                    .activate(glib::clone!(
                        #[weak(rename_to = obj)]
                        self,
                        move |_, _, _| {
                            obj.cmd_file_open();
                        }
                    ))
                    .build(),
                gio::ActionEntryBuilder::new("close")
                    .activate(glib::clone!(
                        #[weak(rename_to = obj)]
                        self,
                        move |_, _, _| {
                            obj.obj().close();
                        }
                    ))
                    .build(),
                gio::ActionEntryBuilder::new("fullscreen")
                    .state(false.into())
                    .change_state(glib::clone!(
                        #[weak(rename_to = obj)]
                        self,
                        move |_, action, state| {
                            let enabled = state.and_then(|v| v.get::<bool>()).unwrap();

                            obj.document_view.set_fullscreen_mode(enabled);

                            if enabled {
                                obj.obj().fullscreen();
                            } else {
                                obj.obj().unfullscreen();
                            }

                            action.set_state(state.unwrap());
                        }
                    ))
                    .build(),
                gio::ActionEntryBuilder::new("escape")
                    .activate(glib::clone!(
                        #[weak(rename_to = obj)]
                        self,
                        move |_, _, _| {
                            obj.cmd_escape();
                        }
                    ))
                    .build(),
                gio::ActionEntryBuilder::new("night-mode")
                    .state(false.into())
                    .change_state(glib::clone!(
                        #[weak(rename_to = obj)]
                        self,
                        move |_, action, state| {
                            let state = state.unwrap();
                            let night_mode = state.get::<bool>().unwrap();

                            action.set_state(state);

                            obj.set_night_mode(night_mode);
                        }
                    ))
                    .build(),
                gio::ActionEntryBuilder::new("presentation")
                    .activate(glib::clone!(
                        #[weak(rename_to = obj)]
                        self,
                        move |_, _, _| {
                            obj.cmd_presentation();
                        }
                    ))
                    .build(),
            ];

            self.obj().add_action_entries(actions);
        }

        fn show_error(&self, error: Option<&glib::Error>) {
            self.error_page.set_description(error.map(|e| e.message()));
            self.set_mode(WindowRunMode::ErrorView);
        }

        fn error_message(&self, error: Option<&glib::Error>, msg: &str) {
            let toast = adw::Toast::builder().timeout(20).title(msg).build();

            if let Some(error) = error {
                toast.set_button_label(Some(&gettext("View Details")));

                toast.connect_button_clicked(glib::clone!(
                    #[weak(rename_to = obj)]
                    self,
                    move |_| obj.error_alert.present(Some(obj.obj().as_ref()))
                ));

                self.error_alert.set_heading(Some(msg));
                self.error_alert.set_body(error.message());
            }

            self.toast_overlay.add_toast(toast);
        }

        fn load_remote_failed(&self, error: &glib::Error) {
            self.error_message(
                Some(error),
                &self
                    .local_path
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .display()
                    .to_string(),
            );

            self.clear_local_uri();
        }

        async fn remote_file_copy_ready(
            &self,
            source: &gio::File,
            result: Result<(), glib::Error>,
        ) {
            let Err(e) = result else {
                self.load_job
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .scheduler_push_job(JobPriority::PriorityNone);

                return;
            };

            if e.matches(gio::IOErrorEnum::NotMounted) {
                let operation = gtk::MountOperation::new(Some(self.obj().as_ref()));

                if let Err(e) = source
                    .mount_enclosing_volume_future(gio::MountMountFlags::NONE, Some(&operation))
                    .await
                {
                    self.load_remote_failed(&e);
                } else {
                    // Volume successfully mounted, try opening the file again
                    self.load_remote_file(source).await;
                }
            } else if e.matches(gio::IOErrorEnum::Cancelled) {
                self.clear_load_job();
                self.clear_local_uri();
            } else {
                self.load_remote_failed(&e);
            }
        }

        fn load_remote_file<'a>(&'a self, file: &'a gio::File) -> LocalBoxFuture<'a, ()> {
            async move {
                if self.local_path.borrow().is_none() {
                    // We'd like to keep extension of source uri since
                    // it helps to resolve some mime types, say cbz.
                    let base_name = self.edit_name.borrow().clone();
                    let template = format!("document.XXXXXX-{base_name}");
                    match papers_document::mkstemp_file(&template) {
                        Ok(file) => {
                            self.load_job
                                .borrow()
                                .as_ref()
                                .unwrap()
                                .set_uri(&file.uri());

                            self.local_path.replace(file.path());
                        }
                        Err(e) => {
                            self.error_message(Some(&e), &gettext("Failed to Load Remote File."));
                            return;
                        }
                    }
                }

                let target_file = gio::File::for_path(self.local_path.borrow().as_ref().unwrap());

                self.loader_view.set_uri(file.uri());
                self.set_mode(WindowRunMode::LoaderView);

                let (result, mut stream) = file.copy_future(
                    &target_file,
                    gio::FileCopyFlags::OVERWRITE,
                    glib::Priority::DEFAULT,
                );

                use futures::stream::StreamExt;

                glib::spawn_future_local(glib::clone!(
                    #[weak(rename_to = obj)]
                    self,
                    async move {
                        while let Some((n, total)) = stream.next().await {
                            if total < 0 {
                                return;
                            }

                            obj.loader_view.set_fraction(n as f64 / total as f64);
                        }
                    }
                ));

                let result = result.await;

                self.remote_file_copy_ready(file, result).await;
            }
            .boxed_local()
        }

        fn set_filenames(&self, file: &gio::File) {
            let attributes = [
                gio::FILE_ATTRIBUTE_STANDARD_DISPLAY_NAME.as_str(),
                gio::FILE_ATTRIBUTE_STANDARD_EDIT_NAME.as_str(),
            ]
            .join(",");
            let info = file.query_info(
                &attributes,
                gio::FileQueryInfoFlags::NONE,
                gio::Cancellable::NONE,
            );

            let (display_name, edit_name) = match info {
                Ok(info) => {
                    let display_name = info.display_name().to_string();
                    let edit_name = if info.has_attribute(gio::FILE_ATTRIBUTE_STANDARD_EDIT_NAME) {
                        info.edit_name().to_string()
                    } else {
                        display_name.clone()
                    };
                    (display_name, edit_name)
                }
                Err(e) => {
                    glib::g_warning!("", "Failed to query file info: {}", e.message());

                    let basename = file.basename().unwrap().display().to_string();
                    (basename.clone(), basename)
                }
            };

            self.document_view.set_filenames(&display_name, &edit_name);

            self.display_name.replace(display_name);
            self.edit_name.replace(edit_name);
        }

        pub(super) fn init_metadata_with_default_values(&self, file: &gio::File) {
            if !papers_view::Metadata::is_file_supported(file) {
                return;
            }

            let metadata = papers_view::Metadata::new(file);

            let boolean_properties = [
                "continuous",
                "dual-page",
                "dual-page-odd-left",
                "fullscreen",
                "window-maximized",
            ];

            for property in boolean_properties {
                if !metadata.has_key(property) {
                    metadata.set_boolean(property, self.default_settings.boolean(property));
                }
            }

            if !metadata.has_key("rtl") {
                metadata.set_boolean(
                    "rtl",
                    gtk::Widget::default_direction() == TextDirection::Rtl,
                );
            }

            if !metadata.has_key("sizing-mode") {
                let enum_class = glib::EnumClass::new::<SizingMode>();
                let mode = self.default_settings.enum_("sizing-mode");
                let mode = enum_class.value(mode).unwrap().nick();

                metadata.set_string("sizing-mode", mode);
            }

            if !metadata.has_key("zoom") {
                metadata.set_double("zoom", self.default_settings.double("zoom"));
            }

            self.metadata.replace(Some(metadata));
        }

        fn reload_local(&self, file: &gio::File, request: ReloadRequest) {
            let job = JobLoad::new();
            job.set_uri(&file.uri());

            let id = job.connect_finished(glib::clone!(
                #[weak(rename_to = obj)]
                self,
                move |job| {
                    obj.clear_reload_job();
                    if !obj.reload_is_current(&request) || job.is_succeeded().is_err() {
                        obj.dest.take();
                        return;
                    }

                    // A form can still have focus, and an already modified
                    // document can have more edits than the user approved.
                    let Some(document) = obj.document_view.prepare_reload() else {
                        return;
                    };
                    let revision = document.edit_revision();
                    if revision == request.revision {
                        obj.document_view
                            .reload_document(job.loaded_document().as_ref());
                    } else if let Some(text) = obj.document_view.modified_description() {
                        let mut updated = request.clone();
                        updated.revision = revision;
                        obj.confirm_reload(updated, text);
                    }
                }
            ));

            job.scheduler_push_job(JobPriority::PriorityNone);
            self.reload_job.replace(Some(job));
            self.reload_job_handler.replace(Some(id));
        }

        async fn reload_document(&self, request: ReloadRequest) {
            // A save or a new document may have superseded a queued reload
            // or a confirmation dialog, including saves from another window.
            if !self.reload_is_current(&request) {
                return;
            }
            self.dest.take();

            let Some(file) = self.file.borrow().clone() else {
                return;
            };
            let target = self.local_path.borrow().as_ref().map(gio::File::for_path);
            let Some(target) = target else {
                self.reload_local(&file, request);
                return;
            };

            // In-place saves update the original, not the download. A stale
            // cache is unsafe even if the server's mtime has not advanced.
            let (result, _) = file.copy_future(
                &target,
                gio::FileCopyFlags::OVERWRITE,
                glib::Priority::DEFAULT,
            );

            let result = result.await;
            if !self.reload_is_current(&request) {
                return;
            }
            if let Err(e) = result {
                if !e.matches(gio::IOErrorEnum::Cancelled) {
                    self.error_message(Some(&e), &gettext("Failed to Reload Document."));
                }
            } else {
                self.reload_local(&target, request);
            }
        }

        fn queue_reload(&self, request: ReloadRequest) {
            let task = glib::spawn_future_local(glib::clone!(
                #[weak(rename_to = obj)]
                self,
                async move {
                    obj.reload_document(request).await;
                }
            ));
            self.reload_task.replace(Some(task));
        }

        fn reload_is_current(&self, request: &ReloadRequest) -> bool {
            self.monitor.borrow().as_ref() == Some(&request.monitor)
                && !request.monitor.is_suspended()
                && request.monitor.generation() == request.generation
                && self.obj().document().as_ref() == Some(&request.document)
        }

        fn file_changed(&self, monitor: PpsFileMonitor) {
            if self.monitor.borrow().as_ref() != Some(&monitor)
                || monitor.is_suspended()
                || self.reload_dialog_open.get()
            {
                return;
            }
            self.clear_reload_job();
            let Some(document) = self.document_view.prepare_reload() else {
                return;
            };
            let request = ReloadRequest {
                generation: monitor.generation(),
                monitor,
                revision: document.edit_revision(),
                document,
            };
            if let Some(text) = self.document_view.modified_description() {
                self.confirm_reload(request, text);
            } else {
                self.queue_reload(request);
            }
        }

        fn setup_window_size(&self) {
            // HACK: Mutte seems send a configure event of the original size
            // if we set the window size immediately after the dialog is closed
            let window = self.obj().clone();

            glib::timeout_add_local_once(
                std::time::Duration::from_millis(100),
                glib::clone!(
                    #[weak(rename_to = obj)]
                    self,
                    move || {
                        obj.default_settings.delay();
                        obj.default_settings
                            .bind("window-width", &window, "default-width")
                            .build();
                        obj.default_settings
                            .bind("window-height", &window, "default-height")
                            .build();
                        obj.default_settings
                            .bind("window-maximized", &window, "maximized")
                            .build();
                        // When the window is resized, the sidebar may incorrectly grab the focus
                        glib::timeout_add_local_once(
                            std::time::Duration::from_millis(100),
                            glib::clone!(
                                #[weak(rename_to = obj)]
                                obj,
                                move || {
                                    if obj.mode.get() != WindowRunMode::Presentation {
                                        obj.document_view.focus_view()
                                    }
                                }
                            ),
                        );
                    }
                ),
            );
        }

        pub(super) fn open(
            &self,
            file: &impl IsA<gio::File>,
            dest: Option<&papers_document::LinkDest>,
            mode: Option<WindowRunMode>,
        ) {
            // Try to use FUSE-backed files if possible to avoid downloading.
            let local_uri = file
                .path()
                .and_then(|p| glib::filename_to_uri(p, None).ok());
            self.open_with_local_uri(file.as_ref(), local_uri, dest, mode);
        }

        pub(super) fn open_with_local_uri(
            &self,
            file: &gio::File,
            local_uri: Option<glib::GString>,
            dest: Option<&papers_document::LinkDest>,
            mode: Option<WindowRunMode>,
        ) {
            self.clear_load_job();
            self.clear_reload_job();
            self.clear_local_uri();

            self.dest.replace(dest.cloned());

            // Create a monitor for the document
            let monitor = PpsFileMonitor::new(&file.uri());
            monitor.connect_closure(
                "changed",
                false,
                closure_local!(
                    #[weak_allow_none(rename_to = obj)]
                    self,
                    move |monitor: PpsFileMonitor| {
                        if let Some(obj) = obj {
                            obj.file_changed(monitor);
                        }
                    }
                ),
            );
            self.monitor.replace(Some(monitor));

            let file_uri = file.uri();
            let uri = local_uri.as_ref().unwrap_or(&file_uri);

            self.set_filenames(file);
            self.init_metadata_with_default_values(file);

            self.setup_window_size();

            let load_job = papers_view::JobLoad::new();
            load_job.set_uri(uri);

            let dest = dest.cloned();

            let id = load_job.connect_finished(glib::clone!(
                #[weak(rename_to = obj)]
                self,
                #[strong]
                mode,
                move |job| {
                    let uri = obj.obj().uri().unwrap();

                    match job.is_succeeded() {
                        Ok(()) => {
                            let document = job.loaded_document().unwrap();

                            // Handle PDF page mode feature
                            let mut pending_mode = WindowRunMode::Normal;
                            if let Some(info) = document.info()
                                && let Some(page_mode) = info.start_mode()
                                && page_mode == DocumentMode::FullScreen
                            {
                                pending_mode = WindowRunMode::Presentation;
                            }

                            if let Some(m) = mode {
                                pending_mode = m;
                            }

                            obj.document_view.open_document(
                                &document,
                                obj.file.borrow().as_ref().unwrap(),
                                obj.metadata.borrow().clone().as_ref(),
                                dest.as_ref(),
                                pending_mode,
                            );

                            obj.document_view
                                .set_inverted_colors(obj.settings.boolean("night-mode"));

                            match pending_mode {
                                WindowRunMode::Presentation => obj.run_presentation(),
                                WindowRunMode::Fullscreen => {
                                    WidgetExt::activate_action(
                                        obj.obj().as_ref(),
                                        "win.fullscreen",
                                        None,
                                    )
                                    .unwrap();
                                    obj.set_mode(pending_mode);
                                }
                                _ => obj.set_mode(pending_mode),
                            }

                            gtk::RecentManager::default().add_item(&uri);

                            #[cfg(feature = "with-keyring")]
                            if let Some(password) = job.password() {
                                let flags = job.password_save();
                                glib::spawn_future_local(async move {
                                    if let Err(e) =
                                        crate::keyring::save_password(&uri, &password, flags).await
                                    {
                                        glib::g_warning!("", "Failed to save password: {e}");
                                    }
                                });
                            }

                            obj.clear_load_job();
                        }
                        Err(e) => {
                            glib::spawn_future_local(glib::clone!(
                                #[weak]
                                job,
                                async move {
                                    if e.matches(papers_document::DocumentError::Encrypted) {
                                        obj.set_mode(WindowRunMode::PasswordView);

                                        // First look whether password is in keyring
                                        #[cfg(feature = "with-keyring")]
                                        match crate::keyring::lookup_password(&uri).await {
                                            Ok(Some(password)) => {
                                                if job.password().is_some_and(|p| p == password) {
                                                    // Password in keyring is wrong
                                                    job.set_password(None);
                                                } else {
                                                    job.set_password(Some(&password));
                                                    job.scheduler_push_job(
                                                        JobPriority::PriorityNone,
                                                    );
                                                    return;
                                                }
                                            }
                                            Ok(None) => {}
                                            Err(e) => {
                                                glib::g_warning!(
                                                    "",
                                                    "Failed to lookup password: {e}"
                                                );
                                            }
                                        }

                                        // We need to ask the user for a password
                                        let wrong_password = job.password().is_some();

                                        job.set_password(None);
                                        obj.password_view
                                            .set_filename(obj.display_name.borrow().as_str());
                                        obj.password_view.ask_password(wrong_password);
                                        obj.set_mode(WindowRunMode::PasswordView)
                                    } else {
                                        obj.show_error(Some(&e));

                                        obj.clear_load_job();
                                        obj.clear_local_uri();
                                    }
                                }
                            ));
                        }
                    }
                }
            ));

            self.load_job.replace(Some(load_job.clone()));
            self.load_job_handler.replace(Some(id));

            self.file.replace(Some(file.clone()));

            let file = file.clone();

            glib::spawn_future_local(glib::clone!(
                #[weak(rename_to = obj)]
                self,
                async move {
                    // Check if the file comes from a remote GVFS backend (like Google Drive, SMB, SFTP, etc.)
                    // These usually need to be copied locally to avoid access or seek issues.
                    let is_gvfs = file
                        .uri_scheme()
                        .map(|scheme| {
                            // List of GVFS backends that should be copied locally:
                            // - Network: smb, ftp, sftp, dav/davs, nfs
                            // - Cloud: google-drive, onedrive
                            // - Mobile: afc (ios), mtp (android)
                            // - Other: afp (Apple Filing Protocol)
                            matches!(
                                scheme.as_str(),
                                "afc"
                                    | "afp"
                                    | "dav"
                                    | "davs"
                                    | "ftp"
                                    | "google-drive"
                                    | "mtp"
                                    | "nfs"
                                    | "onedrive"
                                    | "sftp"
                                    | "smb"
                            )
                        })
                        .unwrap_or(false);

                    // If the file doesn't have a normal local path or if it's remote file,
                    // then copy it locally before opening to avoid permission or access problems.
                    if local_uri.is_none() || is_gvfs {
                        obj.load_remote_file(&file).await;
                    } else {
                        // File appears to be local, but verify it's actually seekable.
                        // Some FUSE-backed GVFS filesystems may provide paths but still have seekability issues
                        let result = file.read_future(glib::Priority::DEFAULT).await;

                        match result {
                            Ok(stream) => {
                                // Check If the stream doesn’t support seeking at all, then treat it as remote.
                                if !stream.can_seek() {
                                    return obj.load_remote_file(&file).await;
                                }

                                // Verify that G_SEEK_END works because
                                // some GVFS backends claim to support seeking, but fail when using G_SEEK_END.
                                let seekable = stream.upcast_ref::<gio::Seekable>();
                                if seekable
                                    .seek(0, glib::SeekType::End, gio::Cancellable::NONE)
                                    .is_err()
                                {
                                    return obj.load_remote_file(&file).await;
                                }

                                // If stream is properly seekable, load directly
                                obj.loader_view.set_fraction(-1_f64);
                                obj.set_mode(WindowRunMode::LoaderView);
                                load_job.scheduler_push_job(papers_view::JobPriority::PriorityNone);
                            }
                            Err(_) => {
                                // If it failed to open stream, try copying to local
                                obj.load_remote_file(&file).await;
                            }
                        }
                    }
                }
            ));
        }

        fn set_night_mode(&self, night_mode: bool) {
            self.document_view.set_inverted_colors(night_mode);

            let manager = adw::StyleManager::for_display(&WidgetExt::display(&self.obj().clone()));

            let color_scheme = if night_mode {
                adw::ColorScheme::ForceDark
            } else {
                adw::ColorScheme::Default
            };

            manager.set_color_scheme(color_scheme);

            self.settings
                .set_boolean("night-mode", night_mode)
                .expect("failed to save night-mode");
        }

        fn settings_key_for_directory(dir: UserDirectory) -> String {
            match dir {
                UserDirectory::Pictures => "pictures-directory",
                _ => "document-directory",
            }
            .into()
        }

        fn file_dialog_restore_folder(&self, dialog: &gtk::FileDialog, dir: UserDirectory) {
            let settings = self.settings.get();
            let key = Self::settings_key_for_directory(dir);

            let folder = settings.get::<Option<String>>(&key).map(PathBuf::from);
            let folder = folder
                .or_else(|| glib::user_special_dir(dir))
                .unwrap_or_else(glib::home_dir);

            dialog.set_initial_folder(Some(&gio::File::for_path(folder)));
        }

        fn file_dialog_save_folder(&self, file: Option<&gio::File>, dir: UserDirectory) {
            let folder = file.and_then(|f| f.parent());

            // store 'nothing' if the folder is the default one
            let path = folder
                .filter(|f| f.path() != glib::user_special_dir(dir))
                .and_then(|f| f.path())
                .and_then(|path| path.into_os_string().into_string().ok());

            let settings = self.settings.get();
            let key = Self::settings_key_for_directory(dir);

            settings
                .set(&key, path)
                .expect("Failed to save folder path");
        }

        fn cmd_file_open(&self) {
            let dialog = gtk::FileDialog::builder().modal(true).build();

            papers_document::Document::factory_add_filters(&dialog, Document::NONE);

            self.file_dialog_restore_folder(&dialog, UserDirectory::Documents);

            glib::spawn_future_local(glib::clone!(
                #[weak(rename_to = obj)]
                self,
                async move {
                    let Ok(files) = dialog.open_multiple_future(Some(obj.obj().as_ref())).await
                    else {
                        return;
                    };

                    for f in files.iter::<gio::File>() {
                        let f = f.unwrap();
                        let uri = f.uri();

                        if obj.obj().uri().is_some_and(|u| u != uri) {
                            spawn(Some(&f), None, None);
                        } else {
                            obj.open(&f, None, None);
                        }
                    }

                    if files.n_items() > 0 {
                        let file = files.item(0).and_downcast::<gio::File>();

                        obj.file_dialog_save_folder(file.as_ref(), UserDirectory::Documents);
                    }
                }
            ));
        }
    }

    #[gtk::template_callbacks]
    impl PpsWindow {
        #[template_callback]
        fn window_fullscreened(&self) {
            let obj = self.obj();

            if !obj.is_fullscreen() {
                obj.change_action_state("fullscreen", &false.into());
            }
        }

        #[template_callback]
        fn night_mode_changed(&self) {
            let night_mode = self.settings.boolean("night-mode");

            let current = self
                .obj()
                .action_state("night-mode")
                .unwrap()
                .get::<bool>()
                .unwrap();

            if night_mode != current {
                self.obj()
                    .change_action_state("night-mode", &night_mode.into());
            }
        }

        #[template_callback]
        fn loader_view_cancelled(&self) {
            // FIXME: cancellable
            self.set_mode(WindowRunMode::StartView);
        }

        #[template_callback]
        fn password_view_unlock(&self, password: &str, flags: gio::PasswordSave) {
            debug_assert!(self.load_job().is_some());

            if let Some(load_job) = self.load_job() {
                load_job.set_password(Some(password));
                load_job.set_password_save(flags);
                load_job.scheduler_push_job(JobPriority::PriorityNone);
            }
        }

        #[template_callback]
        fn password_view_cancelled(&self) {
            if self.mode.get() == WindowRunMode::StartView {
                self.clear_load_job();
            }
        }

        fn launch_external_uri(&self, action: &LinkAction) {
            let context = WidgetExt::display(&self.obj().clone()).app_launch_context();
            let uri = action.uri().unwrap();
            let file = gio::File::for_uri(&uri);

            let uri = if file.uri_scheme().is_some() {
                uri.to_string()
            } else if uri.starts_with("www.") {
                // Not a valid uri, assume https if it starts with www
                format!("https://{uri}")
            } else {
                return;
            };

            debug!("Launch external uri: {uri}");

            glib::spawn_future_local(glib::clone!(
                #[weak(rename_to = obj)]
                self,
                async move {
                    if let Err(e) =
                        gio::AppInfo::launch_default_for_uri_future(&uri, Some(&context)).await
                    {
                        obj.error_message(Some(&e), &gettext("Unable to open external link"));
                    }
                }
            ));
        }

        #[template_callback]
        fn external_link_clicked(&self, action: &LinkAction) {
            if action.action_type() == LinkActionType::ExternalUri {
                self.launch_external_uri(action);
            }
        }

        #[template_callback]
        fn presentation_finished(&self) {
            WidgetExt::activate_action(self.obj().as_ref(), "win.escape", None)
                .expect("Can't activate action win.escape");
        }

        #[template_callback]
        fn drag_data_received(&self, value: glib::BoxedValue) -> bool {
            let Ok(file_list) = value.get_owned::<gdk::FileList>() else {
                return false;
            };

            for file in file_list.files() {
                let uri = file.uri();
                let current_uri = self.file.borrow().as_ref().map(|f| f.uri());

                // Only open the file if we don't have an uri, or if it's
                // different to our current one. Don't reload the current open
                // document!
                if let Some(current_uri) = current_uri {
                    if current_uri != uri {
                        crate::application::spawn(Some(&file), None, None);
                    }
                } else {
                    self.open(&file, None, None);
                }
            }

            true
        }
    }
}

glib::wrapper! {
    pub struct PpsWindow(ObjectSubclass<imp::PpsWindow>)
        @extends gtk::Widget, gtk::Window, gtk::ApplicationWindow, adw::ApplicationWindow,
        @implements gtk::Native, gio::ActionGroup, gio::ActionMap, gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Root, gtk::ShortcutManager;
}

impl PpsWindow {
    pub fn new() -> Self {
        glib::Object::builder()
            .property("application", gio::Application::default())
            .property("show-menubar", false)
            .build()
    }

    pub fn uri(&self) -> Option<String> {
        self.imp().file.borrow().as_ref().map(|f| f.uri().into())
    }

    pub(crate) fn suspend_file_monitor(
        &self,
        file: &gio::File,
    ) -> Option<crate::file_monitor::FileMonitorGuard> {
        self.imp().suspend_file_monitor(file)
    }

    pub fn open(
        &self,
        file: &gio::File,
        dest: Option<&papers_document::LinkDest>,
        mode: Option<WindowRunMode>,
    ) {
        self.imp().open(file, dest, mode)
    }

    pub fn document(&self) -> Option<papers_document::Document> {
        self.imp().document_view.model().document()
    }

    pub fn is_empty(&self) -> bool {
        self.imp().document_view.is_empty() && self.imp().load_job.borrow().is_none()
    }

    pub fn metadata(&self) -> Option<papers_view::Metadata> {
        self.imp().metadata.borrow().clone()
    }

    pub fn print_range(&self, first_page: i32, last_page: i32) {
        self.imp().document_view.print_range(first_page, last_page);
    }

    pub fn open_copy(
        &self,
        metadata: Option<&papers_view::Metadata>,
        dest: Option<&LinkDest>,
        display_name: &str,
        edit_name: &str,
    ) {
        self.imp()
            .open_copy(metadata, dest, display_name, edit_name);
    }
}

impl Default for PpsWindow {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use papers_document::DocumentAnnotations;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    #[track_caller]
    fn pump_until(mut condition: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() && Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(condition(), "timed out waiting for the document operation");
    }

    fn pump_for(duration: Duration) {
        let until = Instant::now() + duration;
        pump_until(|| Instant::now() >= until);
    }

    fn make_pdf() -> Vec<u8> {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [11 0 R] >> >>".to_string(),
            "<< /Type /Pages /Count 8 /Kids [3 0 R 4 0 R 5 0 R 6 0 R 7 0 R 8 0 R 9 0 R 10 0 R] >>"
                .to_string(),
        ];
        for page in 0..8 {
            let annots = if page == 0 { "/Annots [11 0 R]" } else { "" };
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 800] /Resources << >> {annots} >>"
            ));
        }
        objects.push(
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (name) /V (old) /Rect [10 10 90 30] /P 3 0 R >>"
                .to_string(),
        );
        let mut pdf = "%PDF-1.4\n".to_string();
        let mut offsets = Vec::new();
        for (i, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{}\nendobj\n", i + 1, object));
        }
        let xref = pdf.len();
        pdf.push_str(&format!(
            "xref\n0 {}\n0000000000 65535 f \n",
            objects.len() + 1
        ));
        for offset in offsets {
            pdf.push_str(&format!("{offset:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        ));
        pdf.into_bytes()
    }

    fn text_field(
        document: &Document,
    ) -> (papers_document::DocumentForms, papers_document::FormField) {
        let forms = document
            .clone()
            .dynamic_cast::<papers_document::DocumentForms>()
            .unwrap();
        let field = forms
            .form_fields(&document.page(0).unwrap())
            .unwrap()
            .nth(0)
            .unwrap()
            .data()
            .and_downcast::<papers_document::FormField>()
            .unwrap();
        (forms, field)
    }

    fn assert_saved_text(file: &gio::File, expected: &str) {
        let saved = Document::factory_get_document(&file.uri()).unwrap();
        saved.load(&file.uri()).unwrap();
        let (forms, field) = text_field(&saved);
        assert_eq!(
            forms.form_field_text_get_text(&field).as_deref(),
            Some(expected)
        );
    }

    // The worker has made its snapshot. Its finished callback still has to
    // run on the main context, which we intentionally do not pump here.
    fn save_until_serialized(
        save: &gtk::Shortcut,
        document_view: &PpsDocumentView,
        document: &Document,
    ) {
        let (serialized, ready) = std::sync::mpsc::channel();
        let handler = document.connect_modified_notify(move |doc| {
            if !doc.is_modified() {
                let _ = serialized.send(());
            }
        });
        activate_shortcut(save, document_view);
        ready.recv_timeout(Duration::from_secs(10)).unwrap();
        document.disconnect(handler);
    }

    fn find_widget<T: IsA<gtk::Widget>>(widget: &gtk::Widget) -> Option<T> {
        if let Ok(view) = widget.clone().downcast::<T>() {
            return Some(view);
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(view) = find_widget(&widget) {
                return Some(view);
            }
            child = widget.next_sibling();
        }
        None
    }

    fn approve_reload(window: &PpsWindow) {
        let dialog = window
            .visible_dialog()
            .and_downcast::<adw::AlertDialog>()
            .unwrap();
        assert_eq!(dialog.default_response().as_deref(), Some("yes"));
        dialog
            .default_widget()
            .and_downcast::<gtk::Button>()
            .unwrap()
            .emit_clicked();
    }

    fn wait_for_reload_start(window: &PpsWindow) {
        // Dispatch one main-context iteration at a time. The worker can finish
        // immediately, but the replacement must wait for its main-thread callback.
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while window.imp().reload_job.borrow().is_none() {
            assert!(Instant::now() < deadline, "reload did not start");
            context.iteration(false);
        }
    }

    fn annotations_during_reload_require_confirmation(window: &PpsWindow) {
        let document = window.document().unwrap();
        let annotations = document.dynamic_cast_ref::<DocumentAnnotations>().unwrap();
        let page = document.page(4).unwrap();
        let monitor = window.imp().monitor.borrow().clone().unwrap();
        monitor.emit_by_name::<()>("changed", &[]);

        // First interrupt a clean reload, then one that the user approved
        // while the document was already marked modified.
        for count in 1..=2 {
            wait_for_reload_start(window);
            let annotation = papers_document::AnnotationText::new(&page);
            annotation.set_label("Test author");
            annotation.set_contents(&format!("during reload {count}"));
            annotations.add_annotation(&annotation);
            pump_until(|| window.imp().reload_job.borrow().is_none());
            assert_eq!(
                window.document().as_ref(),
                Some(&document),
                "reload lost edit {count}"
            );
            assert_eq!(annotations.annotations(&page).len(), count);
            approve_reload(window);
        }
        // This time there are no more edits. Do not ask again.
        pump_until(|| {
            window.document().as_ref() != Some(&document) && window.visible_dialog().is_none()
        });
        assert!(!window.document().unwrap().is_modified());
    }

    fn focused_form_requires_reload_confirmation(window: &PpsWindow) {
        let document = window.document().unwrap();
        let document_view = window.imp().document_view.clone();
        let view = find_widget::<papers_view::View>(document_view.upcast_ref()).unwrap();
        // Only search the PDF view. The page selector also contains an entry.
        let editor = || find_widget::<gtk::Entry>(view.upcast_ref());
        pump_until(|| editor().is_some_and(|entry| entry.is_mapped()));
        let entry = editor().unwrap();
        assert!(entry.grab_focus());
        assert_eq!(entry.text(), "old");
        entry.set_text("Typing");
        assert!(RootExt::focus(window).unwrap().is_ancestor(&entry));
        let (forms, field) = text_field(&document);
        assert_eq!(
            forms.form_field_text_get_text(&field).as_deref(),
            Some("old")
        );
        assert!(!document.is_modified());

        let monitor = window.imp().monitor.borrow().clone().unwrap();
        monitor.emit_by_name::<()>("changed", &[]);
        let replaced = || window.document().as_ref() != Some(&document);
        pump_until(|| window.visible_dialog().is_some() || replaced());
        assert!(
            !replaced(),
            "reload discarded a focused form without asking"
        );
        assert_eq!(
            forms.form_field_text_get_text(&field).as_deref(),
            Some("Typing")
        );

        // Dismissing the warning must leave the live document intact.
        // Repeated notifications must not stack more confirmation dialogs.
        monitor.emit_by_name::<()>("changed", &[]);
        window.visible_dialog().unwrap().close();
        pump_until(|| window.visible_dialog().is_none());
        assert!(!replaced());
        monitor.emit_by_name::<()>("changed", &[]);
        approve_reload(window);
        wait_for_reload_start(window);
        assert!(entry.grab_focus());
        entry.set_text("Still typing");
        pump_until(|| window.imp().reload_job.borrow().is_none());
        assert!(!replaced(), "reload discarded input typed during loading");
        assert_eq!(
            forms.form_field_text_get_text(&field).as_deref(),
            Some("Still typing")
        );
        approve_reload(window);
        pump_until(|| replaced() && window.visible_dialog().is_none());
        let reloaded = window.document().unwrap();
        assert!(!reloaded.is_modified());
        let (forms, field) = text_field(&reloaded);
        assert_eq!(
            forms.form_field_text_get_text(&field).as_deref(),
            Some("old")
        );
    }

    fn trigger_contains(trigger: &gtk::ShortcutTrigger, expected: &gtk::ShortcutTrigger) -> bool {
        if let Some(alternative) = trigger.downcast_ref::<gtk::AlternativeTrigger>() {
            trigger_contains(&alternative.first(), expected)
                || trigger_contains(&alternative.second(), expected)
        } else {
            trigger.to_str() == expected.to_str()
        }
    }

    fn find_shortcuts(
        widget: &gtk::Widget,
        trigger: &gtk::ShortcutTrigger,
        found: &mut Vec<(gtk::Widget, gtk::Shortcut)>,
    ) {
        let controllers = widget.observe_controllers();
        for i in 0..controllers.n_items() {
            let Some(controller) = controllers
                .item(i)
                .and_downcast::<gtk::ShortcutController>()
            else {
                continue;
            };
            for j in 0..controller.n_items() {
                let shortcut = controller.item(j).and_downcast::<gtk::Shortcut>().unwrap();
                if shortcut
                    .trigger()
                    .is_some_and(|t| trigger_contains(&t, trigger))
                {
                    found.push((widget.clone(), shortcut));
                }
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            find_shortcuts(&widget, trigger, found);
            child = widget.next_sibling();
        }
    }

    fn document_shortcut(
        widget: &gtk::Widget,
        accelerator: &str,
        action_name: &str,
    ) -> gtk::Shortcut {
        let trigger = gtk::ShortcutTrigger::parse_string(accelerator).unwrap();
        let mut found = Vec::new();
        find_shortcuts(widget, &trigger, &mut found);
        // GTK also creates signal shortcuts for the Save As menu button.
        // Check the document's named shortcut, independent of those menu widgets.
        found.retain(|(_, shortcut)| {
            shortcut
                .action()
                .is_some_and(|a| a.is::<gtk::NamedAction>())
        });
        assert_eq!(found.len(), 1, "expected one binding for {accelerator}");
        let (_, shortcut) = found.pop().unwrap();
        let action = shortcut
            .action()
            .and_downcast::<gtk::NamedAction>()
            .unwrap();
        assert_eq!(
            action.action_name(),
            action_name,
            "wrong action for {accelerator}"
        );
        shortcut
    }

    fn activate_shortcut(shortcut: &gtk::Shortcut, widget: &impl IsA<gtk::Widget>) {
        assert!(shortcut.action().unwrap().activate(
            gtk::ShortcutActionFlags::empty(),
            widget,
            shortcut.arguments().as_ref(),
        ));
    }

    fn downloaded_document_saves_to_original(app: &PpsApplication) {
        // An optional shared scratch directory lets the same test exercise
        // a real GVfs localtest:/// mount without any network credentials.
        let shared = std::env::var_os("PAPERS_TEST_GVFS_DIR").map(PathBuf::from);
        let dir = shared
            .clone()
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("papers-download-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("original.pdf");
        std::fs::write(&path, make_pdf()).unwrap();
        let original = gio::File::for_path(&path);
        let window = PpsWindow::new();
        if shared.is_some() {
            let remote = gio::File::for_uri(&original.uri().replacen("file:", "localtest:", 1));
            assert!(remote.path().is_none());
            window.open(&remote, None, None);
        } else {
            // Force the download path for an otherwise ordinary disposable PDF.
            window
                .imp()
                .open_with_local_uri(&original, None, None, None);
        }
        window.present();
        pump_until(|| window.document().is_some());
        let cache = window.imp().local_path.borrow().clone().unwrap();
        let document = window.document().unwrap();
        let view = window.imp().document_view.clone();
        let monitor = window.imp().monitor.borrow().clone().unwrap();
        let save = document_shortcut(view.upcast_ref(), "<Ctrl>S", "doc.save");
        assert_eq!(window.uri(), view.uri());
        assert_eq!(document.uri(), Some(gio::File::for_path(&cache).uri()));
        assert_ne!(window.uri().as_deref(), document.uri().as_deref());

        let annotation = papers_document::AnnotationText::new(&document.page(4).unwrap());
        annotation.set_label("Test author");
        annotation.set_contents("downloaded");
        document
            .dynamic_cast_ref::<DocumentAnnotations>()
            .unwrap()
            .add_annotation(&annotation);
        activate_shortcut(&save, &view);
        assert!(monitor.is_suspended());
        pump_until(|| !monitor.is_suspended());
        assert!(view.modified_description().is_none());
        let saved = Document::factory_get_document(&original.uri()).unwrap();
        saved.load(&original.uri()).unwrap();
        assert_eq!(
            saved
                .dynamic_cast_ref::<DocumentAnnotations>()
                .unwrap()
                .annotations(&saved.page(4).unwrap())
                .len(),
            1
        );

        // A second window shares the document and the original's monitor.
        window.open_copy(None, None, "original.pdf", "original.pdf");
        let other = app
            .windows()
            .into_iter()
            .filter_map(|w| w.downcast::<PpsWindow>().ok())
            .find(|w| w != &window && w.document().as_ref() == Some(&document))
            .unwrap();
        assert_eq!(window.uri(), other.uri());
        let (forms, field) = text_field(&document);
        // Edit after the monitor check, before the download can finish.
        // Taking the revision only when JobLoad starts would lose this edit.
        monitor.emit_by_name::<()>("changed", &[]);
        forms.form_field_text_set_text(&field, "OtherWindow");
        pump_until(|| {
            window.visible_dialog().is_some() || window.document().as_ref() != Some(&document)
        });
        assert_eq!(window.document().as_ref(), Some(&document));
        activate_shortcut(&save, &other.imp().document_view.get());
        assert!(monitor.is_suspended());
        pump_until(|| !monitor.is_suspended());
        assert_saved_text(&original, "OtherWindow");
        // The other window's completed save invalidates the old prompt.
        approve_reload(&window);
        pump_until(|| window.visible_dialog().is_none());
        assert_eq!(window.document().as_ref(), Some(&document));
        other.close();
        assert!(cache.is_file());

        // A failed transfer must leave the live edits available for Retry.
        let backup = dir.join("backup.pdf");
        forms.form_field_text_set_text(&field, "RetryDownload");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        activate_shortcut(&save, &view);
        assert!(monitor.is_suspended());
        window.close();
        pump_until(|| !monitor.is_suspended() && window.visible_dialog().is_some());
        assert!(window.is_visible() && !monitor.is_suspended());
        assert!(view.modified_description().is_some());
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
        // Restoring the original can notify the monitor while Retry is open.
        // A destructive reload must not become the default action here.
        monitor.emit_by_name::<()>("changed", &[]);
        let dialog = window
            .visible_dialog()
            .and_downcast::<adw::AlertDialog>()
            .unwrap();
        assert_eq!(dialog.default_response().as_deref(), Some("retry"));
        dialog
            .default_widget()
            .and_downcast::<gtk::Button>()
            .unwrap()
            .emit_clicked();
        pump_until(|| !monitor.is_suspended() && window.visible_dialog().is_none());
        assert_saved_text(&original, "RetryDownload");
        assert!(view.modified_description().is_none());

        // A reload must fetch the updated original, not reopen the stale cache.
        monitor.emit_by_name::<()>("changed", &[]);
        pump_until(|| window.document().as_ref() != Some(&document));
        let reloaded = window.document().unwrap();
        let (forms, field) = text_field(&reloaded);
        assert_eq!(
            forms.form_field_text_get_text(&field).as_deref(),
            Some("RetryDownload")
        );
        // Cancelling a second failed write must keep the close prompt and
        // allow the user to recover to an independent destination.
        forms.form_field_text_set_text(&field, "SeparateCopy");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        activate_shortcut(&save, &view);
        assert!(monitor.is_suspended());
        window.close();
        pump_until(|| !monitor.is_suspended() && window.visible_dialog().is_some());
        window.visible_dialog().unwrap().close();
        pump_until(|| window.visible_dialog().is_none());
        assert!(view.modified_description().is_some());
        window.close();
        pump_until(|| window.visible_dialog().is_some());
        assert!(window.is_visible());
        window.visible_dialog().unwrap().close();
        pump_until(|| window.visible_dialog().is_none());
        let copy = gio::File::for_path(dir.join("copy.pdf"));
        view.save_copy_to(&copy);
        pump_until(|| view.modified_description().is_none());
        assert_saved_text(&copy, "SeparateCopy");
        window.close();
        pump_until(|| !window.is_visible());
        drop(window);
        pump_until(|| !cache.exists());
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
        assert_saved_text(&original, "RetryDownload");
        assert_saved_text(&copy, "SeparateCopy");
        papers_view::Job::scheduler_wait();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(copy.path().unwrap()).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn in_place_save_keeps_document_page_and_scroll_and_external_reload_still_works() {
        gtk::init().unwrap();
        let context = glib::MainContext::default();
        let _context = context.acquire().unwrap();
        let app = PpsApplication::new();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = PpsWindow::new();
        let path =
            std::env::temp_dir().join(format!("papers-save-view-{}.pdf", std::process::id()));
        std::fs::write(&path, make_pdf()).unwrap();
        let file = gio::File::for_path(&path);
        window.open(&file, None, None);
        window.present();
        pump_until(|| window.document().is_some());
        pump_for(Duration::from_millis(500));

        let document_view = window.imp().document_view.clone();
        // Resolve the shortcuts loaded from the compiled UI resource. Calling
        // doc.save directly would miss a Ctrl+S accidentally bound to save-as.
        let save = document_shortcut(document_view.upcast_ref(), "<Ctrl>S", "doc.save");
        document_shortcut(document_view.upcast_ref(), "<Ctrl><Shift>S", "doc.save-as");
        let model = document_view.model();
        focused_form_requires_reload_confirmation(&window);
        annotations_during_reload_require_confirmation(&window);
        model.set_page(4);
        pump_for(Duration::from_millis(500));
        let view = find_widget::<papers_view::View>(document_view.upcast_ref()).unwrap();
        let scroll = view.dynamic_cast::<gtk::Scrollable>().unwrap();
        let vertical = scroll.vadjustment().unwrap();
        vertical.set_value(vertical.value() + 120.0);
        pump_for(Duration::from_secs(2));
        let page = model.page();
        let scroll = vertical.value();
        let document = window.document().unwrap();
        let reloads = Rc::new(Cell::new(0));
        model.connect_document_notify(glib::clone!(
            #[strong]
            reloads,
            move |_| reloads.set(reloads.get() + 1)
        ));

        for cycle in 0..3 {
            // Also cancel a reload that was queued before this save began.
            window
                .imp()
                .monitor
                .borrow()
                .as_ref()
                .unwrap()
                .emit_by_name::<()>("changed", &[]);
            let annotation = papers_document::AnnotationText::new(&document.page(4).unwrap());
            annotation.set_label("Test author");
            annotation.set_contents(&format!("save cycle {cycle}"));
            document
                .dynamic_cast_ref::<DocumentAnnotations>()
                .unwrap()
                .add_annotation(&annotation);
            activate_shortcut(&save, &document_view);
            // A repeated Ctrl+S must not cancel the running save or its guard.
            activate_shortcut(&save, &document_view);
            pump_until(|| {
                !window
                    .imp()
                    .monitor
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .is_suspended()
            });
            // Cover both immediate monitor events and the five-second fallback.
            pump_for(Duration::from_secs(6));
            assert_eq!(reloads.get(), 0, "own saves must not replace the document");
            assert_eq!(window.document(), Some(document.clone()));
            assert_eq!(model.page(), page);
            assert!(
                (vertical.value() - scroll).abs() < 0.01,
                "save changed the scroll position from {scroll} to {} in cycle {cycle}",
                vertical.value()
            );
            let saved = Document::factory_get_document(&file.uri()).unwrap();
            saved.load(&file.uri()).unwrap();
            assert_eq!(saved.n_pages(), 8);
            let annotations = saved
                .dynamic_cast_ref::<DocumentAnnotations>()
                .unwrap()
                .annotations(&saved.page(4).unwrap());
            assert_eq!(annotations.len(), cycle + 1);
        }

        // The backend clears its flags when serialization succeeds. Force
        // transfer failure after that stage, then retry the same live edits.
        let (forms, field) = text_field(&document);
        forms.form_field_text_set_text(&field, "RetryMe");
        let backup = path.with_extension("backup.pdf");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        save_until_serialized(&save, &document_view, &document);
        window.close();
        assert!(window.is_visible());
        pump_until(|| window.visible_dialog().is_some());
        assert!(path.is_dir());
        assert!(window.is_visible());
        assert!(!document.is_modified());
        assert!(document_view.modified_description().is_some());
        assert_eq!(reloads.get(), 0);
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();

        let dialog = window
            .visible_dialog()
            .and_downcast::<adw::AlertDialog>()
            .unwrap();
        dialog
            .default_widget()
            .and_downcast::<gtk::Button>()
            .unwrap()
            .emit_clicked();
        pump_until(|| {
            !window
                .imp()
                .monitor
                .borrow()
                .as_ref()
                .unwrap()
                .is_suspended()
        });
        assert!(window.is_visible());
        assert!(document_view.modified_description().is_none());
        assert_saved_text(&file, "RetryMe");

        // An external edit still reloads after the successful retry.
        std::fs::write(&path, make_pdf()).unwrap();
        pump_until(|| reloads.get() > 0);

        let document = window.document().unwrap();
        let (forms, field) = text_field(&document);
        forms.form_field_text_set_text(&field, "First");
        save_until_serialized(&save, &document_view, &document);
        forms.form_field_text_set_text(&field, "Second");
        activate_shortcut(&save, &document_view);
        window.close();
        window.close();
        assert!(
            window.is_visible(),
            "the window closed before the queue finished"
        );
        pump_until(|| !window.is_visible());
        assert_saved_text(&file, "Second");
        papers_view::Job::scheduler_wait();
        std::fs::remove_file(path).unwrap();

        downloaded_document_saves_to_original(&app);
        if glib::find_program_in_path("xz").is_some() {
            compressed_document_finishes_queued_saves_before_close();
        }
    }

    fn compressed_document_finishes_queued_saves_before_close() {
        let path = std::env::temp_dir().join(format!("papers-xz-{}.pdf", std::process::id()));
        std::fs::write(&path, make_pdf()).unwrap();
        assert!(
            std::process::Command::new("xz")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let path = path.with_extension("pdf.xz");
        let file = gio::File::for_path(&path);
        let window = PpsWindow::new();
        window.open(&file, None, None);
        window.present();
        pump_until(|| window.document().is_some());
        let document = window.document().unwrap();
        let view = window.imp().document_view.clone();
        let save = document_shortcut(view.upcast_ref(), "<Ctrl>S", "doc.save");
        let (forms, field) = text_field(&document);
        let monitor = window.imp().monitor.borrow().clone().unwrap();
        let generation = monitor.generation();
        forms.form_field_text_set_text(&field, "Queued");
        // Submit both saves before the first finished callback can run. Each
        // actual write suspends the monitor and advances its generation.
        activate_shortcut(&save, &view);
        activate_shortcut(&save, &view);
        assert!(monitor.is_suspended());
        window.close();
        assert!(window.is_visible());
        pump_until(|| !window.is_visible());
        assert!(!monitor.is_suspended());
        assert_eq!(monitor.generation(), generation + 2);
        assert_saved_text(&file, "Queued");
        papers_view::Job::scheduler_wait();
        std::fs::remove_file(path).unwrap();
    }
}
