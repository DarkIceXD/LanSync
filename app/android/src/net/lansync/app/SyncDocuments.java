package net.lansync.app;

import android.content.Context;
import android.database.*;
import android.os.*;
import android.provider.DocumentsContract.Document;
import android.provider.DocumentsContract.Root;
import android.provider.DocumentsProvider;
import android.webkit.MimeTypeMap;
import java.io.*;
import java.util.Locale;

/** Makes the app-owned sync folder available through Android's system file picker. */
public final class SyncDocuments extends DocumentsProvider {
  static final String AUTHORITY = "net.lansync.app.documents";
  static final String ROOT = "files";
  static final String HOME = "home";
  // Files in a shared sync folder are not listed, only opened on behalf of the app.
  private static final String SHARED = "shared";
  private static final String[] DOCS = {
    Document.COLUMN_DOCUMENT_ID,
    Document.COLUMN_DISPLAY_NAME,
    Document.COLUMN_MIME_TYPE,
    Document.COLUMN_SIZE,
    Document.COLUMN_LAST_MODIFIED,
    Document.COLUMN_FLAGS
  };
  private static final String[] ROOTS = {
    Root.COLUMN_ROOT_ID,
    Root.COLUMN_DOCUMENT_ID,
    Root.COLUMN_TITLE,
    Root.COLUMN_FLAGS,
    Root.COLUMN_ICON
  };

  @Override
  public boolean onCreate() {
    return true;
  }

  private File root() throws IOException {
    File file = Platform.folder(getContext());
    if (!file.isDirectory() && !file.mkdirs() && !file.isDirectory()) throw new IOException();
    return file;
  }

  private static boolean safe(String name) {
    return !name.isEmpty()
        && !name.equals(".")
        && !name.equals("..")
        && !name.equalsIgnoreCase(".lansync-work")
        && !name.contains("/")
        && name.indexOf(0) < 0;
  }

  private static File shared() throws IOException {
    return Environment.getExternalStorageDirectory().getCanonicalFile();
  }

  static String documentId(Context context, File file) throws IOException {
    String path = file.getCanonicalPath();
    String home = Platform.folderPath(context) + "/";
    if (path.startsWith(home)) return HOME + "/" + path.substring(home.length());
    String shared = shared() + "/";
    if (path.startsWith(shared)) return SHARED + "/" + path.substring(shared.length());
    throw new IOException("This file is not on shared storage.");
  }

  private File resolve(String id) throws FileNotFoundException {
    try {
      if (id.equals(HOME)) return root();
      boolean home = id.startsWith(HOME + "/");
      if (!home && !id.startsWith(SHARED + "/")) throw new IOException();
      File file = home ? root() : shared();
      for (String part : id.substring(id.indexOf('/') + 1).split("/", -1)) {
        if (!safe(part)) throw new IOException();
        file = new File(file, part);
        if (!file.equals(file.getCanonicalFile())) throw new IOException();
      }
      if (!file.exists()) throw new IOException();
      return file;
    } catch (IOException e) {
      throw new FileNotFoundException("Unavailable file");
    }
  }

  private static MatrixCursor cursor(String[] provided, String[] defaults) {
    return new MatrixCursor(provided == null ? defaults : provided);
  }

  @Override
  public Cursor queryRoots(String[] projection) {
    MatrixCursor c = cursor(projection, ROOTS);
    c.newRow()
        .add(Root.COLUMN_ROOT_ID, ROOT)
        .add(Root.COLUMN_DOCUMENT_ID, HOME)
        .add(Root.COLUMN_TITLE, "LANSync files")
        .add(Root.COLUMN_FLAGS, Root.FLAG_SUPPORTS_CREATE | Root.FLAG_LOCAL_ONLY | Root.FLAG_SUPPORTS_IS_CHILD)
        .add(Root.COLUMN_ICON, getContext().getApplicationInfo().icon);
    return c;
  }

  static String mime(File file) {
    if (file.isDirectory()) return Document.MIME_TYPE_DIR;
    String name = file.getName();
    String mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(
        name.substring(name.lastIndexOf('.') + 1).toLowerCase(Locale.ROOT));
    return mime == null ? "application/octet-stream" : mime;
  }

  private static void addFile(MatrixCursor c, String id, File file) {
    String name = file.getName();
    int flags =
        file.isDirectory() ? Document.FLAG_DIR_SUPPORTS_CREATE : Document.FLAG_SUPPORTS_WRITE;
    if (!id.equals(HOME)) flags |= Document.FLAG_SUPPORTS_RENAME | Document.FLAG_SUPPORTS_DELETE;
    c.newRow()
        .add(Document.COLUMN_DOCUMENT_ID, id)
        .add(Document.COLUMN_DISPLAY_NAME, id.equals(HOME) ? "LANSync files" : name)
        .add(Document.COLUMN_MIME_TYPE, mime(file))
        .add(Document.COLUMN_SIZE, file.length())
        .add(Document.COLUMN_LAST_MODIFIED, file.lastModified())
        .add(Document.COLUMN_FLAGS, flags);
  }

  @Override
  public Cursor queryDocument(String id, String[] projection) throws FileNotFoundException {
    MatrixCursor c = cursor(projection, DOCS);
    addFile(c, id, resolve(id));
    return c;
  }

  @Override
  public Cursor queryChildDocuments(String id, String[] projection, String sort)
      throws FileNotFoundException {
    MatrixCursor c = cursor(projection, DOCS);
    File[] children = resolve(id).listFiles();
    if (children == null) throw new FileNotFoundException();
    for (File child : children) {
      if (!safe(child.getName())) continue;
      String childId = id + "/" + child.getName();
      try {
        addFile(c, childId, resolve(childId));
      } catch (FileNotFoundException ignored) {
      }
    }
    return c;
  }

  @Override
  public boolean isChildDocument(String parent, String child) {
    try {
      resolve(parent);
      resolve(child);
      return child.startsWith(parent + "/");
    } catch (FileNotFoundException e) {
      return false;
    }
  }

  @Override
  public ParcelFileDescriptor openDocument(String id, String mode, CancellationSignal signal)
      throws FileNotFoundException {
    File f = resolve(id);
    if (!f.isFile()) throw new FileNotFoundException();
    return ParcelFileDescriptor.open(f, ParcelFileDescriptor.parseMode(mode));
  }

  @Override
  public String createDocument(String parent, String mime, String name)
      throws FileNotFoundException {
    if (!safe(name)) throw new FileNotFoundException();
    boolean folder = Document.MIME_TYPE_DIR.equals(mime);
    File dir = resolve(parent);
    int dot = folder ? -1 : name.lastIndexOf('.');
    String stem = dot > 0 ? name.substring(0, dot) : name;
    String extension = dot > 0 ? name.substring(dot) : "";
    // Like Android's own storage, number a new file instead of refusing a used name.
    for (int copy = 0; copy < 100; copy++) {
      String unique = copy == 0 ? name : stem + " (" + copy + ")" + extension;
      File f = new File(dir, unique);
      try {
        if (folder ? f.mkdir() : f.createNewFile()) return parent + "/" + unique;
        if (!f.exists()) break;
      } catch (IOException e) {
        break;
      }
    }
    throw new FileNotFoundException("Could not create file");
  }

  @Override
  public String renameDocument(String id, String name) throws FileNotFoundException {
    if (id.equals(HOME) || !safe(name)) throw new FileNotFoundException();
    File old = resolve(id);
    try {
      java.nio.file.Files.move(old.toPath(), new File(old.getParentFile(), name).toPath());
    } catch (IOException e) {
      throw new FileNotFoundException("Could not rename file");
    }
    return id.substring(0, id.lastIndexOf('/') + 1) + name;
  }

  @Override
  public void deleteDocument(String id) throws FileNotFoundException {
    if (id.equals(HOME) || !resolve(id).delete())
      throw new FileNotFoundException("Remove directory contents first");
  }
}
