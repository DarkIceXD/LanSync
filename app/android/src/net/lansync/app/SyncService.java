package net.lansync.app;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Intent;
import android.net.wifi.WifiManager;
import android.os.IBinder;
import android.os.PowerManager;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicInteger;

/** Keeps the process, CPU and LAN broadcasts available while the app syncs. */
public final class SyncService extends Service {
  static { System.loadLibrary("nsh"); }

  private static final String STOP = "net.lansync.app.STOP";
  private static final String CHANNEL = "folder-sync";
  private static final int NOTICE = 41;
  // Starts and stops take turns, and only the last one ends the service.
  private final ExecutorService worker = Executors.newSingleThreadExecutor();

  // The app can stop a sync and start the next one before Android destroys this
  // service, which must then leave the new sync alone.
  private final AtomicInteger unfinished = new AtomicInteger();

  /** Runs the sync that the app announced until it ends. Returns at once without one. */
  private native void sync();

  private static native void pause();

  private static native void stop();

  @Override public void onCreate() {
    getSystemService(NotificationManager.class).createNotificationChannel(
        new NotificationChannel(CHANNEL, "Folder sync", NotificationManager.IMPORTANCE_LOW));
  }

  @Override public int onStartCommand(Intent intent, int flags, int startId) {
    boolean stopping = intent != null && STOP.equals(intent.getAction());
    startForeground(NOTICE, notification(stopping ? "Stopping sync" : "Starting sync", -1));
    if (stopping) pause();
    unfinished.incrementAndGet();
    worker.execute(() -> {
      PowerManager.WakeLock wake = getSystemService(PowerManager.class)
          .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "LANSync:transfer");
      WifiManager wifi = getApplicationContext().getSystemService(WifiManager.class);
      // A device without Wi-Fi can still sync over Ethernet.
      WifiManager.MulticastLock multicast =
          wifi == null ? null : wifi.createMulticastLock("lansync-discovery");
      wake.acquire();
      if (multicast != null) multicast.acquire();
      try {
        sync();
      } finally {
        if (multicast != null) multicast.release();
        wake.release();
        unfinished.decrementAndGet();
        stopSelf(startId);
      }
    });
    return START_NOT_STICKY;
  }

  /** Rust calls this when the status changes. The percentage is negative without a transfer. */
  private void show(String status, int percent) {
    getSystemService(NotificationManager.class).notify(NOTICE, notification(status, percent));
  }

  private Notification notification(String status, int percent) {
    PendingIntent open = PendingIntent.getActivity(this, 0,
        getPackageManager().getLaunchIntentForPackage(getPackageName()), PendingIntent.FLAG_IMMUTABLE);
    PendingIntent pause = PendingIntent.getService(this, 0,
        new Intent(this, SyncService.class).setAction(STOP), PendingIntent.FLAG_IMMUTABLE);
    Notification.Builder notice = new Notification.Builder(this, CHANNEL)
        .setSmallIcon(getResources().getIdentifier("sync_status", "drawable", getPackageName()))
        .setContentTitle("LANSync")
        .setContentText(status)
        .setContentIntent(open)
        .setOnlyAlertOnce(true)
        .setOngoing(true)
        .addAction(new Notification.Action.Builder(null, "Pause", pause).build());
    if (percent >= 0) notice.setProgress(100, percent, false);
    return notice.build();
  }

  @Override public void onDestroy() {
    if (unfinished.get() > 0) stop();
    worker.shutdown();
  }

  @Override public IBinder onBind(Intent intent) {
    return null;
  }
}
