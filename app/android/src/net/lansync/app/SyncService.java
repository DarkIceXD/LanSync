package net.lansync.app;

import android.app.*;
import android.content.*;
import android.net.wifi.WifiManager;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import java.io.*;

public final class SyncService extends Service {
  static final String STOP = "net.lansync.app.STOP";
  private static final int NOTICE = 41;
  private static final String CHANNEL = "folder-sync";
  private boolean stopping;
  private Thread worker;
  private PowerManager.WakeLock wake;
  private WifiManager.MulticastLock multicast;

  private Notification notification(String status) {
    PendingIntent view =
        PendingIntent.getActivity(
            this,
            0,
            new Intent(this, MainActivity.class),
            PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
    PendingIntent pause =
        PendingIntent.getService(
            this,
            1,
            new Intent(this, SyncService.class).setAction(STOP),
            PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
    return new Notification.Builder(this, CHANNEL)
        .setSmallIcon(R.drawable.sync_status)
        .setContentTitle("LANSync")
        .setContentText(status)
        .setContentIntent(view)
        .setOnlyAlertOnce(true)
        .setOngoing(true)
        .addAction(new Notification.Action.Builder(null, "Pause", pause).build())
        .build();
  }

  @Override
  public int onStartCommand(Intent intent, int flags, int startId) {
    if (intent != null && STOP.equals(intent.getAction())) {
      stopEngine();
      if (worker == null) stopSelf();
      return START_NOT_STICKY;
    }
    if (worker != null) return START_NOT_STICKY;
    Engine.serviceState(Engine.STARTING, null);
    getSystemService(NotificationManager.class)
        .createNotificationChannel(
            new NotificationChannel(CHANNEL, "Folder sync", NotificationManager.IMPORTANCE_LOW));
    startForeground(NOTICE, notification("Starting sync"));
    worker = new Thread(this::runEngine, "lansync-service");
    worker.start();
    return START_NOT_STICKY;
  }

  private void runEngine() {
    try {
      wake =
          getSystemService(PowerManager.class)
              .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "LANSync:transfer");
      wake.acquire();
      WifiManager wifi = (WifiManager) getApplicationContext().getSystemService(WIFI_SERVICE);
      if (wifi != null) {
        multicast = wifi.createMulticastLock("lansync-discovery");
        multicast.acquire();
      }
      Engine.configure(this);
      synchronized (this) {
        if (stopping) return;
        Engine.setRunning(true);
      }
      Engine.serviceState(Engine.STOPPING, null);
      String previous = "";
      String status;
      while ((status = Engine.nextStatus(previous)) != null) {
        getSystemService(NotificationManager.class).notify(NOTICE, notification(status));
        previous = status;
      }
    } catch (Exception e) {
      Engine.serviceState(Engine.STOPPING, e.toString());
    } finally {
      if (multicast != null && multicast.isHeld()) multicast.release();
      if (wake != null && wake.isHeld()) wake.release();
      new Handler(Looper.getMainLooper())
          .post(
              () -> {
                stopForeground(STOP_FOREGROUND_REMOVE);
                stopSelf();
              });
    }
  }

  private synchronized void stopEngine() {
    stopping = true;
    if (worker != null) {
      try { Engine.setRunning(false); }
      catch (IOException e) { Engine.serviceState(Engine.STOPPING, e.toString()); }
    }
  }

  @Override
  public void onDestroy() {
    stopEngine();
    Engine.serviceState(Engine.IDLE, null);
    super.onDestroy();
  }

  @Override
  public IBinder onBind(Intent intent) {
    return null;
  }
}
