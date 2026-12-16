package net.lansync.app;

import android.content.Context;
import android.content.SharedPreferences;
import java.io.File;
import java.io.IOException;

final class Engine {
  static { System.loadLibrary("nsh"); }

  static File folder(Context context) { return new File(context.getFilesDir(), "Sync"); }

  static synchronized void configure(Context c) throws IOException {
    SharedPreferences old = c.getSharedPreferences("MainActivity", Context.MODE_PRIVATE);
    initialize(new File(c.getApplicationInfo().nativeLibraryDir, "liblansync.so").getPath(),
        new File(c.getNoBackupFilesDir(), "profile").getPath(), folder(c).getPath(),
        old.getString("address", ""));
    if (old.contains("address")) old.edit().remove("address").apply();
  }

  private static native void initialize(String engine, String state, String folder, String oldAddress)
      throws IOException;
  static native void setRunning(boolean running) throws IOException;
  static native String nextStatus(String previous) throws IOException;
  static final int IDLE = 0, STARTING = 1, STOPPING = 2;
  static native void serviceState(int phase, String failure);
}
