package net.lansync.app;

import android.Manifest;
import android.app.*;
import android.content.*;
import android.content.pm.PackageManager;
import android.net.Uri;
import android.os.*;
import android.provider.DocumentsContract;
import android.provider.Settings;
import com.longbridge.nsh.NshHostReply;
import com.longbridge.nsh.NshView;
import java.io.*;
import java.util.Map;

public final class MainActivity extends Activity {
  private static final int TREE = 11, ALL_FILES = 12, STORAGE = 13, NOTICES = 14, OPEN = 15;
  private NshView nsh;
  private File selected;
  private boolean notificationPending;

  @Override
  public void onCreate(Bundle saved) {
    super.onCreate(saved);
    selected = Engine.folder(this);
    if (saved != null) {
      selected = new File(saved.getString("folder", selected.getPath()));
      notificationPending = saved.getBoolean("noticePending");
    }
    try { Engine.configure(this); }
    catch (IOException e) {
      new AlertDialog.Builder(this).setTitle("Could not open LANSync").setMessage(e.getMessage())
          .setPositiveButton("Close", (dialog, button) -> finish()).show();
      return;
    }
    if (notificationPending) Engine.serviceState(Engine.STARTING, null);
    nsh = new NshView(this);
    nsh.setErrorListener(message -> new AlertDialog.Builder(this)
        .setTitle("Could not open LANSync").setMessage(message).setPositiveButton("Close", null).show());
    nsh.handle("android", (data, reply) -> {
      try {
        Map<?, ?> action = (Map<?, ?>) data;
        act((String) action.get("op"), (String) action.get("value"), reply);
      } catch (Exception e) {
        reply.reject(e.toString());
      }
    });
    setContentView(nsh);
    nsh.send("folder", selected.getPath());
    nsh.runRustApp("nsh");
  }

  private void act(String op, String value, NshHostReply reply) throws Exception {
    switch (op) {
      case "choose": case "folder-settings":
        reply.resolve(sharedStorage(op.equals("folder-settings")));
        return;
      case "select-folder": select(value.isEmpty() ? Engine.folder(this) : new File(value)); break;
      case "browse": browse(new File(value)); break;
      case "copy":
        ClipData clip = ClipData.newPlainText("LANSync invitation", value);
        if (Build.VERSION.SDK_INT >= 33) {
          PersistableBundle extras = new PersistableBundle();
          extras.putBoolean("android.content.extra.IS_SENSITIVE", true);
          clip.getDescription().setExtras(extras);
        }
        getSystemService(android.content.ClipboardManager.class).setPrimaryClip(clip);
        break;
      case "start":
        if (Build.VERSION.SDK_INT >= 33
            && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
            && !getPreferences(0).getBoolean("noticeAsked", false)) {
          notificationPending = true;
          Engine.serviceState(Engine.STARTING, null);
          getPreferences(0).edit().putBoolean("noticeAsked", true).apply();
          requestPermissions(new String[] {Manifest.permission.POST_NOTIFICATIONS}, NOTICES);
        } else startSync();
        break;
      case "pause":
        if (!notificationPending)
          startService(new Intent(this, SyncService.class).setAction(SyncService.STOP));
        break;
      default: throw new IOException("Unknown Android action: " + op);
    }
    reply.resolve(null);
  }

  private void startSync() {
    try {
      startForegroundService(new Intent(this, SyncService.class));
      Engine.serviceState(Engine.STARTING, null);
    } catch (RuntimeException e) {
      Engine.serviceState(Engine.IDLE, e.toString());
    }
  }

  @Override protected void onSaveInstanceState(Bundle out) {
    super.onSaveInstanceState(out);
    out.putString("folder", selected.getPath());
    out.putBoolean("noticePending", notificationPending);
  }

  @Override protected void onDestroy() {
    if (notificationPending && isFinishing()) Engine.serviceState(Engine.IDLE, null);
    if (nsh != null) nsh.destroy();
    super.onDestroy();
  }

  @Override public void onBackPressed() {
    if (nsh == null || !nsh.handleBack()) super.onBackPressed();
  }

  private void select(File folder) {
    selected = folder;
    nsh.send("folder", folder.getPath());
  }

  private boolean isAppFolder(File folder) {
    File appFolder = Engine.folder(this);
    if (folder.equals(appFolder)) return true;
    try {
      return java.nio.file.Files.isSameFile(folder.toPath(), appFolder.toPath());
    } catch (IOException e) {
      return false;
    }
  }

  private String sharedStorage(boolean openSettings) {
    if (Build.VERSION.SDK_INT >= 30 && !Environment.isExternalStorageManager()) {
      if (!openSettings) return "needs-folder-access";
      try {
        startActivityForResult(new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
            Uri.parse("package:" + getPackageName())), ALL_FILES);
      } catch (ActivityNotFoundException e) {
        startActivityForResult(new Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION), ALL_FILES);
      }
    } else if (Build.VERSION.SDK_INT < 30
        && checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE)
            != PackageManager.PERMISSION_GRANTED) {
      requestPermissions(
          new String[] {
            Manifest.permission.READ_EXTERNAL_STORAGE, Manifest.permission.WRITE_EXTERNAL_STORAGE
          },
          STORAGE);
    } else pickTree();
    return null;
  }

  private void pickTree() {
    startActivityForResult(new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE), TREE);
  }

  @Override
  public void onRequestPermissionsResult(int request, String[] names, int[] results) {
    super.onRequestPermissionsResult(request, names, results);
    if (request == NOTICES && notificationPending) {
      notificationPending = false;
      startSync();
    }
    if (request == STORAGE) {
      if (checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE)
          == PackageManager.PERMISSION_GRANTED) pickTree();
      else nsh.send("error", "Allow storage access in Android settings to use a shared folder.");
    }
  }

  private void browse(File folder) {
    Uri start;
    if (isAppFolder(folder))
      start = DocumentsContract.buildDocumentUri(SyncDocuments.AUTHORITY, "home");
    else {
      java.nio.file.Path base = Environment.getExternalStorageDirectory().toPath();
      java.nio.file.Path path = folder.toPath();
      start = path.startsWith(base) ? DocumentsContract.buildDocumentUri(
          "com.android.externalstorage.documents", "primary:" + base.relativize(path)) : null;
    }
    Intent open =
        new Intent(Intent.ACTION_OPEN_DOCUMENT)
            .setType("*/*")
            .addCategory(Intent.CATEGORY_OPENABLE);
    if (start != null) open.putExtra(DocumentsContract.EXTRA_INITIAL_URI, start);
    startActivityForResult(open, OPEN);
  }

  @Override
  public void onActivityResult(int request, int result, Intent data) {
    super.onActivityResult(request, result, data);
    if (request == ALL_FILES
        && Build.VERSION.SDK_INT >= 30
        && Environment.isExternalStorageManager()) {
      pickTree();
      return;
    }
    if (result != RESULT_OK || data == null || data.getData() == null) return;
    Uri uri = data.getData();
    if (request == OPEN) {
      try {
        startActivity(
            new Intent(Intent.ACTION_VIEW)
                .setDataAndType(uri, getContentResolver().getType(uri))
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION));
      } catch (ActivityNotFoundException e) {
        nsh.send("error", "No installed app can open this file.");
      }
    } else if (request == TREE) {
      try {
        if (SyncDocuments.AUTHORITY.equals(uri.getAuthority())
            && DocumentsContract.getTreeDocumentId(uri).equals("home")) {
          select(Engine.folder(this));
          return;
        }
        if (!"com.android.externalstorage.documents".equals(uri.getAuthority()))
          throw new IOException("Choose a local folder on internal shared storage.");
        String id = DocumentsContract.getTreeDocumentId(uri);
        if (!id.startsWith("primary:"))
          throw new IOException("Choose a folder on internal shared storage.");
        File base = Environment.getExternalStorageDirectory().getCanonicalFile();
        File dir = new File(base, id.substring(8)).getCanonicalFile();
        if (!dir.getPath().startsWith(base.getPath() + "/")
            || !dir.isDirectory()
            || !dir.canWrite()) throw new IOException("Choose a writable subfolder.");
        select(dir);
      } catch (Exception e) {
        nsh.send("error", e.toString());
      }
    }
  }

}
