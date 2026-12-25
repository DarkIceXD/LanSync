package net.lansync.app;

import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.net.Uri;
import android.os.Build;
import android.os.Environment;
import android.os.PersistableBundle;
import android.provider.DocumentsContract;
import android.provider.Settings;
import java.io.File;
import java.io.IOException;

/** What the Rust app needs from Android's framework. platform/android.rs calls these methods. */
final class Platform {
  private static final String STORAGE = "com.android.externalstorage.documents";

  private Platform() {}

  static String state(Context context) {
    return new File(context.getNoBackupFilesDir(), "profile").getPath();
  }

  static File folder(Context context) throws IOException {
    return new File(context.getFilesDir(), "Sync").getCanonicalFile();
  }

  /** The name that Android's settings show for this device. */
  static String deviceName(Context context) {
    String name = Settings.Global.getString(context.getContentResolver(), Settings.Global.DEVICE_NAME);
    return name != null ? name : Build.MODEL;
  }

  static String folderPath(Context context) throws IOException {
    return folder(context).getPath();
  }

  /** The settings page that grants access to shared folders, or null once it is granted. */
  static Intent accessSettings(Context context) throws IOException {
    if (Build.VERSION.SDK_INT < 30)
      throw new IOException("Shared folders need Android 11 or later. Use LANSync files instead.");
    if (Environment.isExternalStorageManager()) return null;
    Intent settings = new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
        Uri.fromParts("package", context.getPackageName(), null));
    return settings.resolveActivity(context.getPackageManager()) != null
        ? settings : new Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION);
  }

  static Intent pickFolder(Context context) {
    return new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
  }

  static String pickedFolder(Context context, Intent picked) throws IOException {
    String authority = picked.getData().getAuthority();
    String id = DocumentsContract.getTreeDocumentId(picked.getData());
    if (SyncDocuments.AUTHORITY.equals(authority) && id.equals(SyncDocuments.HOME))
      return folderPath(context);
    if (!STORAGE.equals(authority) || !id.startsWith("primary:"))
      throw new IOException("Choose a folder on internal shared storage.");
    File base = Environment.getExternalStorageDirectory().getCanonicalFile();
    File folder = new File(base, id.substring("primary:".length())).getCanonicalFile();
    if (!folder.getPath().startsWith(base.getPath() + "/") || !folder.isDirectory() || !folder.canWrite())
      throw new IOException("Choose a writable subfolder.");
    return folder.getPath();
  }

  /** Android's file app, opened at a sync folder. */
  static Intent browse(Context context, String path) throws IOException {
    Intent view = new Intent(Intent.ACTION_VIEW);
    if (path.equals(folderPath(context)))
      return view.setDataAndType(DocumentsContract.buildRootUri(SyncDocuments.AUTHORITY, SyncDocuments.ROOT),
          DocumentsContract.Root.MIME_TYPE_ITEM);
    String base = Environment.getExternalStorageDirectory().getCanonicalPath() + "/";
    if (!path.startsWith(base)) throw new IOException("This folder is not on shared storage.");
    return view.setDataAndType(
        DocumentsContract.buildDocumentUri(STORAGE, "primary:" + path.substring(base.length())),
        DocumentsContract.Document.MIME_TYPE_DIR);
  }

  /** An app that shows one file, which gets access to nothing else. */
  static Intent openFile(Context context, String path) throws IOException {
    File file = new File(path);
    if (!file.isFile()) throw new IOException("This file no longer exists.");
    Uri uri = DocumentsContract.buildDocumentUri(
        SyncDocuments.AUTHORITY, SyncDocuments.documentId(context, file));
    Intent view = new Intent(Intent.ACTION_VIEW)
        .setDataAndType(uri, SyncDocuments.mime(file))
        .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
    return Intent.createChooser(view, null).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
  }

  /** Copies the pairing code without showing it in Android's clipboard preview. */
  static void copyCode(Context context, String code) {
    ClipData clip = ClipData.newPlainText("LANSync invitation", code);
    PersistableBundle extras = new PersistableBundle();
    extras.putBoolean("android.content.extra.IS_SENSITIVE", true);
    clip.getDescription().setExtras(extras);
    context.getSystemService(ClipboardManager.class).setPrimaryClip(clip);
  }

  static void startSync(Context context) {
    context.startForegroundService(new Intent(context, SyncService.class));
  }
}
