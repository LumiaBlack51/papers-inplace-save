#include <papers-view.h>
#include <papers-document.h>
#include <glib/gstdio.h>
static gboolean loaded;
static void on_loaded (PpsAnnotationsContext *ctx, gpointer data) { loaded = TRUE; }
static void wait_loaded (void) {
    gint64 deadline = g_get_monotonic_time () + 10 * G_TIME_SPAN_SECOND;
    while (!loaded && g_get_monotonic_time () < deadline) {
        while (g_main_context_iteration (NULL, FALSE));
        g_usleep (1000);
    }
    g_assert_true (loaded);
}
static PpsDocument *open_doc (const char *uri) {
    GError *error = NULL;
    PpsDocument *doc = pps_document_factory_get_document (uri, &error);
    g_assert_no_error (error);
    g_assert_nonnull (doc);
    g_assert_true (pps_document_load (doc, uri, &error));
    g_assert_no_error (error);
    return doc;
}
static void on_finished (PpsJob *job, guint *signals) {
    (*signals)++;
}
static void save (PpsDocument *doc, const char *uri, gboolean expect_success) {
    g_autoptr (PpsJob) job = pps_job_save_new (doc, uri, uri);
    g_autoptr (GError) error = NULL;
    guint signals = 0;
    g_signal_connect (job, "finished", G_CALLBACK (on_finished), &signals);
    pps_job_run (job);
    g_assert_true (pps_job_is_finished (job));
    while (g_main_context_iteration (NULL, FALSE));
    g_assert_cmpuint (signals, ==, 1);
    g_assert_cmpint (pps_job_is_succeeded (job, &error), ==, expect_success);
    if (expect_success)
        g_assert_no_error (error);
    else
        g_assert_nonnull (error);
}
int main (int argc, char **argv) {
    g_assert_true (argc == 2 || argc == 3);
    GError *error = NULL;
    g_autofree char *dir = g_dir_make_tmp ("papers-save-regression-XXXXXX", &error);
    g_assert_no_error (error);
    const char *name = "copy.pdf";
    PpsCompressionType type = PPS_COMPRESSION_NONE;
    if (argc == 3) {
        if (g_str_equal (argv[2], "xz")) {
            name = "copy.pdf.xz";
            type = PPS_COMPRESSION_LZMA;
            /* Install failing xz commands here only during the failure tests. */
            g_autofree char *search_path = g_strjoin (G_SEARCHPATH_SEPARATOR_S, dir, g_getenv ("PATH"), NULL);
            g_assert_true (g_setenv ("PATH", search_path, TRUE));
        } else if (g_str_equal (argv[2], "gzip")) {
            name = "copy.pdf.gz";
            type = PPS_COMPRESSION_GZIP;
        } else {
            g_assert_cmpstr (argv[2], ==, "bzip2");
            name = "copy.pdf.bz2";
            type = PPS_COMPRESSION_BZIP2;
        }
    }
    g_assert_true (pps_init ());
    g_autofree char *path = g_build_filename (dir, name, NULL);
    g_autoptr (GFile) source = g_file_new_for_path (argv[1]);
    g_autoptr (GFile) copy = g_file_new_for_path (path);
    if (type != PPS_COMPRESSION_NONE) {
        g_autofree char *source_uri = g_file_get_uri (source);
        g_autofree char *compressed_uri = pps_file_compress (source_uri, type, &error);
        g_assert_no_error (error);
        g_assert_nonnull (compressed_uri);
        g_autoptr (GFile) compressed = g_file_new_for_uri (compressed_uri);
        g_assert_true (g_file_move (compressed, copy, G_FILE_COPY_NONE, NULL, NULL, NULL, &error));
    } else {
        g_assert_true (g_file_copy (source, copy, G_FILE_COPY_NONE, NULL, NULL, NULL, &error));
    }
    g_assert_no_error (error);
    g_autofree char *uri = g_file_get_uri (copy);
    PpsAnnotationModel *annotation_model = pps_annotation_model_new ();
    PpsDocumentModel *model = g_object_new (PPS_TYPE_DOCUMENT_MODEL, "annotation-model", annotation_model, NULL);
    PpsUndoContext *undo = pps_undo_context_new (model);
    PpsAnnotationsContext *ctx = pps_annotations_context_new (model, undo);
    g_signal_connect (ctx, "annots-loaded", G_CALLBACK (on_loaded), NULL);
    PpsDocument *doc = open_doc (uri);
    pps_document_model_set_document (model, doc);
    wait_loaded ();
    GListModel *annots = pps_annotations_context_get_annots_model (ctx);
    guint count = g_list_model_get_n_items (annots);
    for (int cycle = 1; cycle <= 3; cycle++) {
        PpsPoint p = { 40, 40 + cycle * 25 };
        GdkRGBA color = { 0, 0, 0, 1 };
        PpsAnnotation *a = g_object_ref (pps_annotations_context_add_annotation_sync (ctx, 0, PPS_ANNOTATION_TYPE_FREE_TEXT, &p, &p, &color, NULL));
        guint64 added = pps_document_get_edit_revision (doc);
        g_autofree char *contents = g_strdup_printf ("save regression %d", cycle);
        pps_annotation_set_contents (a, contents);
        guint64 edited = pps_document_get_edit_revision (doc);
        g_assert_cmpuint (edited, >, added);
        if (type == PPS_COMPRESSION_LZMA && cycle == 2) {
            g_autoptr (GBytes) before = g_file_load_bytes (copy, NULL, NULL, &error);
            g_assert_no_error (error);
            /* A missing type makes pps_file_compress return NULL without an error. */
            gpointer compression = g_object_steal_data (G_OBJECT (doc), "pps-compression-type");
            save (doc, uri, FALSE);
            g_object_set_data (G_OBJECT (doc), "pps-compression-type", compression);

            /* Neither a partial stream nor empty output may replace the PDF. */
            g_autofree char *xz = g_build_filename (dir, "xz", NULL);
            const char *scripts[] = { "#!/bin/sh\nprintf partial\nexit 1\n", "#!/bin/sh\nexit 0\n" };
            for (guint i = 0; i < G_N_ELEMENTS (scripts); i++) {
                g_assert_true (g_file_set_contents (xz, scripts[i], -1, &error));
                g_assert_no_error (error);
                g_assert_cmpint (g_chmod (xz, 0700), ==, 0);
                save (doc, uri, FALSE);
                g_assert_cmpint (g_unlink (xz), ==, 0);
            }
            g_autoptr (GBytes) after = g_file_load_bytes (copy, NULL, NULL, &error);
            g_assert_no_error (error);
            g_assert_true (g_bytes_equal (before, after));
        }
        save (doc, uri, TRUE);
        g_assert_cmpuint (pps_document_get_edit_revision (doc), ==, edited);
        PpsDocument *next = open_doc (uri);
        loaded = FALSE;
        pps_document_model_set_document (model, next);
        wait_loaded ();
        g_assert_cmpuint (g_list_model_get_n_items (annots), ==, count + cycle);
        gboolean found = FALSE;
        for (guint i = 0; i < g_list_model_get_n_items (annots); i++) {
            g_autoptr (PpsAnnotation) saved = g_list_model_get_item (annots, i);
            if (g_strcmp0 (pps_annotation_get_contents (saved), contents) == 0)
                found = TRUE;
        }
        g_assert_true (found);
        /* A delayed old-widget removal must not alter the reloaded document. */
        pps_annotations_context_remove_annotation (ctx, a);
        g_assert_false (pps_document_get_modified (next));
        g_assert_cmpuint (g_list_model_get_n_items (annots), ==, count + cycle);
        g_object_unref (a);
        g_object_unref (doc);
        doc = next;
    }
    g_object_unref (doc);
    g_object_unref (undo);
    g_object_unref (model);
    g_object_unref (ctx);
    g_object_unref (annotation_model);
    g_assert_true (g_file_delete (copy, NULL, &error));
    g_assert_no_error (error);
    g_autoptr (GFile) directory = g_file_new_for_path (dir);
    g_assert_true (g_file_delete (directory, NULL, &error));
    g_assert_no_error (error);
    pps_shutdown ();
    g_print ("PASS: three in-place JobSave/reopen cycles; annotation counts and stale-removal protection verified\n");
    return 0;
}
