package net.lansync.app;

import android.app.AlarmManager;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.net.wifi.WifiManager;
import android.os.BatteryManager;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.os.SystemClock;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicInteger;

/** Keeps the process available while the app syncs, and the CPU and LAN broadcasts as needed. */
public final class SyncService extends Service {
  static { System.loadLibrary("nsh"); }

  private static final String STOP = "net.lansync.app.STOP";
  private static final String WAKE = "net.lansync.app.WAKE";
  private static final String CHANNEL = "folder-sync";
  private static final int NOTICE = 41;

  /** How long to look for other devices before the phone may sleep, in milliseconds. */
  private static final long SEARCH = 60_000;
  /** How long to wait after a transfer for the next round with another device. */
  private static final long GAP = 10_000;
  /** How long the phone may sleep in between. */
  private static final long SLEEP = 15 * 60_000;

  // Starts and stops take turns, and only the last one ends the service.
  private final ExecutorService worker = Executors.newSingleThreadExecutor();

  // The app can stop a sync and start the next one before Android destroys this
  // service, which must then leave the new sync alone.
  private final AtomicInteger unfinished = new AtomicInteger();

  // Only the main thread uses these.
  private final Handler main = new Handler(Looper.getMainLooper());
  private final Runnable update = this::update;
  private PowerManager.WakeLock wake;
  private WifiManager.MulticastLock multicast;
  private boolean charging;
  private boolean busy;
  /** Until then, the phone stays awake in any case. */
  private long until;

  private final BroadcastReceiver power = new BroadcastReceiver() {
    @Override public void onReceive(Context context, Intent intent) {
      String action = intent.getAction();
      if (Intent.ACTION_POWER_CONNECTED.equals(action)) charging = true;
      if (Intent.ACTION_POWER_DISCONNECTED.equals(action)) charging = false;
      stayAwake(SEARCH);
    }
  };

  /** Runs the sync that the app announced until it ends. Returns at once without one. */
  private native void sync();

  private static native void pause();

  private static native void stop();

  @Override public void onCreate() {
    getSystemService(NotificationManager.class).createNotificationChannel(
        new NotificationChannel(CHANNEL, "Folder sync", NotificationManager.IMPORTANCE_LOW));
    wake = getSystemService(PowerManager.class)
        .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "LANSync:transfer");
    WifiManager wifi = getApplicationContext().getSystemService(WifiManager.class);
    // A device without Wi-Fi can still sync over Ethernet.
    if (wifi != null) multicast = wifi.createMulticastLock("lansync-discovery");
    Intent battery = registerReceiver(null, new IntentFilter(Intent.ACTION_BATTERY_CHANGED));
    charging = battery != null && battery.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) != 0;
    IntentFilter events = new IntentFilter(WAKE);
    events.addAction(Intent.ACTION_SCREEN_ON);
    events.addAction(Intent.ACTION_SCREEN_OFF);
    events.addAction(Intent.ACTION_POWER_CONNECTED);
    events.addAction(Intent.ACTION_POWER_DISCONNECTED);
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
      registerReceiver(power, events, Context.RECEIVER_NOT_EXPORTED);
    } else {
      registerReceiver(power, events);
    }
    stayAwake(SEARCH);
  }

  private void stayAwake(long duration) {
    until = Math.max(until, SystemClock.elapsedRealtime() + duration);
    update();
  }

  // A phone that never sleeps is empty within a day. While nobody uses it, it only
  // looks for changes now and then.
  private void update() {
    main.removeCallbacks(update);
    long left = until - SystemClock.elapsedRealtime();
    boolean used = charging || busy || getSystemService(PowerManager.class).isInteractive();
    AlarmManager alarms = getSystemService(AlarmManager.class);
    if (used || left > 0) {
      if (!wake.isHeld()) wake.acquire();
      if (multicast != null && !multicast.isHeld()) multicast.acquire();
      alarms.cancel(alarm());
      if (!used) main.postDelayed(update, left);
      return;
    }
    // In deep sleep, Android only lets this one through.
    alarms.setAndAllowWhileIdle(AlarmManager.ELAPSED_REALTIME_WAKEUP,
        SystemClock.elapsedRealtime() + SLEEP, alarm());
    release();
  }

  private void release() {
    if (multicast != null && multicast.isHeld()) multicast.release();
    if (wake.isHeld()) wake.release();
  }

  private PendingIntent alarm() {
    return PendingIntent.getBroadcast(this, 0, new Intent(WAKE).setPackage(getPackageName()),
        PendingIntent.FLAG_IMMUTABLE);
  }

  @Override public int onStartCommand(Intent intent, int flags, int startId) {
    boolean stopping = intent != null && STOP.equals(intent.getAction());
    startForeground(NOTICE, notification(stopping ? "Stopping sync" : "Starting sync", -1));
    if (stopping) pause();
    unfinished.incrementAndGet();
    worker.execute(() -> {
      try {
        sync();
      } finally {
        unfinished.decrementAndGet();
        stopSelf(startId);
      }
    });
    return START_NOT_STICKY;
  }

  /**
   * Rust calls this when the status changes. The percentage is negative without a transfer.
   * While busy, a round with another device is running.
   */
  private void show(String status, int percent, boolean busy) {
    getSystemService(NotificationManager.class).notify(NOTICE, notification(status, percent));
    main.post(() -> {
      // Rounds that find nothing follow each other faster than this, so if they
      // counted, the phone would never sleep.
      if (percent >= 0) stayAwake(GAP);
      if (this.busy == busy) return;
      this.busy = busy;
      update();
    });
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
    unregisterReceiver(power);
    main.removeCallbacksAndMessages(null);
    getSystemService(AlarmManager.class).cancel(alarm());
    release();
  }

  @Override public IBinder onBind(Intent intent) {
    return null;
  }
}
