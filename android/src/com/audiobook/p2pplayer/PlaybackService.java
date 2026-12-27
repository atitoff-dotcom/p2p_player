package com.audiobook.p2pplayer;

import android.app.*;
import android.content.*;
import android.content.pm.ServiceInfo;
import android.graphics.*;
import android.hardware.Sensor;
import android.hardware.SensorEvent;
import android.hardware.SensorEventListener;
import android.hardware.SensorManager;
import android.media.MediaMetadata;
import android.media.session.*;
import android.net.wifi.WifiManager;
import android.os.*;

public class PlaybackService extends Service {
    private static final String CH_ID = "audiobook_playback_v2";
    private static final int NOTIF_ID = 1001;
    private static final String ACT_CMD = "com.audiobook.p2pplayer.CMD";
    private static volatile PlaybackService inst;
    private static volatile String cTitle = "AudioBook P2P", cArtist = "";
    private static volatile long cDur = 0L, cPos = 0L;
    private static volatile Bitmap cArt = null;
    private static volatile boolean cPlay = false;
    private static volatile boolean cP2pActive = false;
    private static volatile float cSpeed = 1.0f;
    private static volatile boolean cSleepActive = false;
    private static SensorManager shakeMgr;
    private static SensorEventListener shakeListener;
    private static long lastShakeMs = 0L;
    private static long firstShakeMs = 0L;
    private static int shakeHits = 0;
    private static WifiManager.MulticastLock mcastLock;
    private static volatile boolean batteryOptPrompted = false;
    private MediaSession session;
    private PowerManager.WakeLock wakeLock;
    private WifiManager.WifiLock wifiLock;
    static { try { System.loadLibrary("audiobook_player"); } catch (Throwable ignored) {} }

    public static native void nativeOnAction(int action, long arg);


    public static synchronized void setSleepTimerActive(Context ctx, boolean active) {
        cSleepActive = active;
        if (ctx == null) ctx = inst;
        if (ctx == null) return;
        final Context appCtx = ctx.getApplicationContext();
        try {
            if (active) {
                if (shakeListener == null) {
                    shakeMgr = (SensorManager) appCtx.getSystemService(Context.SENSOR_SERVICE);
                    if (shakeMgr == null) return;
                    Sensor accel = shakeMgr.getDefaultSensor(Sensor.TYPE_ACCELEROMETER);
                    if (accel == null) return;
                    shakeListener = new SensorEventListener() {
                        @Override public void onSensorChanged(SensorEvent event) {
                            if (!cSleepActive || event == null || event.values == null || event.values.length < 3) return;
                            float gx = event.values[0] / SensorManager.GRAVITY_EARTH;
                            float gy = event.values[1] / SensorManager.GRAVITY_EARTH;
                            float gz = event.values[2] / SensorManager.GRAVITY_EARTH;
                            float gForce = (float) Math.sqrt(gx * gx + gy * gy + gz * gz);
                            if (gForce > 2.1f) {
                                long now = SystemClock.elapsedRealtime();
                                if (now - lastShakeMs < 1500L) return;
                                if (now - firstShakeMs > 700L) {
                                    shakeHits = 0;
                                    firstShakeMs = now;
                                }
                                shakeHits++;
                                if (shakeHits >= 2) {
                                    shakeHits = 0;
                                    lastShakeMs = now;
                                    try { nativeOnAction(8, 0L); } catch (Throwable ignored) {}
                                    vibrateShort(appCtx);
                                }
                            }
                        }
                        @Override public void onAccuracyChanged(Sensor sensor, int accuracy) {}
                    };
                    shakeMgr.registerListener(shakeListener, accel, SensorManager.SENSOR_DELAY_UI);
                }
            } else {
                unregisterShake();
            }
        } catch (Throwable ignored) {}
    }

    private static synchronized void unregisterShake() {
        try {
            if (shakeMgr != null && shakeListener != null) {
                shakeMgr.unregisterListener(shakeListener);
            }
        } catch (Throwable ignored) {}
        shakeListener = null;
        shakeHits = 0;
    }

    @SuppressWarnings("deprecation")
    private static void vibrateShort(Context ctx) {
        try {
            Vibrator vib = (Vibrator) ctx.getSystemService(Context.VIBRATOR_SERVICE);
            if (vib != null && vib.hasVibrator()) {
                if (Build.VERSION.SDK_INT >= 26) {
                    vib.vibrate(VibrationEffect.createOneShot(45L, VibrationEffect.DEFAULT_AMPLITUDE));
                } else {
                    vib.vibrate(45L);
                }
            }
        } catch (Throwable ignored) {}
    }

    public static synchronized void setMulticastLock(Context ctx, boolean acquire) {
        if (ctx == null) ctx = inst;
        if (ctx == null) return;
        try {
            if (acquire) {
                if (mcastLock == null) {
                    WifiManager wm = (WifiManager) ctx.getApplicationContext().getSystemService(Context.WIFI_SERVICE);
                    if (wm != null) {
                        mcastLock = wm.createMulticastLock("AudioBookP2P_UPnP");
                        mcastLock.setReferenceCounted(false);
                    }
                }
                if (mcastLock != null && !mcastLock.isHeld()) {
                    mcastLock.acquire();
                }
            } else if (mcastLock != null && mcastLock.isHeld()) {
                mcastLock.release();
            }
        } catch (Throwable ignored) {}
    }

    public static boolean isExternalPowerConnected(Context ctx) {
        if (ctx == null) ctx = inst;
        if (ctx == null) return false;
        try {
            Intent battery = ctx.registerReceiver(null, new IntentFilter(Intent.ACTION_BATTERY_CHANGED));
            if (battery == null) return false;
            int plugged = battery.getIntExtra(BatteryManager.EXTRA_PLUGGED, -1);
            return plugged == BatteryManager.BATTERY_PLUGGED_AC
                || plugged == BatteryManager.BATTERY_PLUGGED_USB
                || plugged == BatteryManager.BATTERY_PLUGGED_WIRELESS;
        } catch (Throwable ignored) {
            return false;
        }
    }

    @SuppressWarnings("BatteryLife")
    public static void requestBatteryOptimizationExemption(Context ctx) {
        if (ctx == null) ctx = inst;
        if (ctx == null || batteryOptPrompted) return;
        batteryOptPrompted = true;
        if (Build.VERSION.SDK_INT < 23) return;
        try {
            Context appCtx = ctx.getApplicationContext();
            PowerManager pm = (PowerManager) appCtx.getSystemService(Context.POWER_SERVICE);
            String pkg = appCtx.getPackageName();
            if (pm != null && !pm.isIgnoringBatteryOptimizations(pkg)) {
                Intent intent = new Intent(android.provider.Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS);
                intent.setData(android.net.Uri.parse("package:" + pkg));
                intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                appCtx.startActivity(intent);
            }
        } catch (Throwable ignored) {}
    }

    public static void updateMetadata(Context ctx, String title, String artist, long durMs, byte[] cover) {
        cTitle = (title != null && !title.isEmpty()) ? title : "AudioBook P2P";
        cArtist = artist != null ? artist : "";
        cDur = Math.max(0L, durMs);
        cArt = makeCover(ctx != null ? ctx : inst, cover, cTitle);
        PlaybackService s = inst;
        if (s != null) s.syncMeta();
        else if (ctx != null && cPlay) startSvc(ctx);
    }

    public static void setP2pActive(Context ctx, boolean active) {
        cP2pActive = active;
        PlaybackService s = inst;
        if (active) {
            if (s != null) s.syncState();
            else if (ctx != null) startSvc(ctx);
        } else if (s != null) {
            if (!cPlay) s.closeSvc();
            else s.syncState();
        }
    }

    public static void updatePlaybackState(Context ctx, boolean playing, long posMs, float speed) {
        cPlay = playing;
        cPos = Math.max(0L, posMs);
        cSpeed = speed > 0f ? speed : 1.0f;
        PlaybackService s = inst;
        if (s != null) s.syncState();
        else if (ctx != null && playing) startSvc(ctx);
    }

    private static void startSvc(Context ctx) {
        try {
            Intent it = new Intent(ctx, PlaybackService.class);
            if (Build.VERSION.SDK_INT >= 26) ctx.startForegroundService(it);
            else ctx.startService(it);
        } catch (Throwable ignored) {}
    }

    public static void dispatchAction(int action, long arg) {
        if (action == 7) {
            cPlay = false;
            try { nativeOnAction(2, 0L); } catch (Throwable ignored) {}
            PlaybackService s = inst;
            if (s != null) s.closeSvc();
            return;
        }
        try { nativeOnAction(action, arg); } catch (Throwable ignored) {}
    }

    @Override public void onCreate() {
        super.onCreate();
        inst = this;
        if (Build.VERSION.SDK_INT >= 26) {
            NotificationChannel ch = new NotificationChannel(CH_ID, "AudioBook", NotificationManager.IMPORTANCE_DEFAULT);
            ch.setSound(null, null);
            ch.enableVibration(false);
            ch.setShowBadge(false);
            ch.setLockscreenVisibility(Notification.VISIBILITY_PUBLIC);
            NotificationManager nm = getSystemService(NotificationManager.class);
            if (nm != null) nm.createNotificationChannel(ch);
        }
        session = new MediaSession(this, "AudioBookP2P");
        session.setFlags(MediaSession.FLAG_HANDLES_MEDIA_BUTTONS | MediaSession.FLAG_HANDLES_TRANSPORT_CONTROLS);
        Intent mb = new Intent(Intent.ACTION_MEDIA_BUTTON).setClass(this, MediaButtonReceiver.class);
        session.setMediaButtonReceiver(PendingIntent.getBroadcast(this, 0, mb, PendingIntent.FLAG_IMMUTABLE));
        session.setCallback(new MediaSession.Callback() {
            @Override public void onPlay() { dispatchAction(1, 0L); }
            @Override public void onPause() { dispatchAction(2, 0L); }
            @Override public void onRewind() { dispatchAction(4, 0L); }
            @Override public void onFastForward() { dispatchAction(5, 0L); }
            @Override public void onSkipToPrevious() { dispatchAction(4, 0L); }
            @Override public void onSkipToNext() { dispatchAction(5, 0L); }
            @Override public void onSeekTo(long pos) { dispatchAction(6, pos); }
            @Override public void onStop() { dispatchAction(7, 0L); }
            @Override public void onCustomAction(String a, Bundle e) { if ("CLOSE".equals(a)) dispatchAction(7, 0L); }
        });
        session.setActive(true);
        try {
            PowerManager pm = (PowerManager) getSystemService(POWER_SERVICE);
            if (pm != null) {
                wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "AudioBookP2P::Playback");
                wakeLock.setReferenceCounted(false);
            }
            WifiManager wm = (WifiManager) getApplicationContext().getSystemService(Context.WIFI_SERVICE);
            if (wm != null) {
                @SuppressWarnings("deprecation")
                int mode = WifiManager.WIFI_MODE_FULL_HIGH_PERF;
                wifiLock = wm.createWifiLock(mode, "AudioBookP2P::P2pWifi");
                wifiLock.setReferenceCounted(false);
            }
        } catch (Throwable ignored) {}
    }

    @Override public int onStartCommand(Intent it, int flags, int id) {
        if (it != null && ACT_CMD.equals(it.getAction())) {
            int code = it.getIntExtra("code", 0);
            if (code != 0) { dispatchAction(code, 0L); if (code == 7) return START_NOT_STICKY; }
        }
        syncMeta();
        return START_NOT_STICKY;
    }

    @Override public void onDestroy() {
        unregisterShake();
        try { if (wakeLock != null && wakeLock.isHeld()) wakeLock.release(); } catch (Throwable ignored) {}
        try { if (wifiLock != null && wifiLock.isHeld()) wifiLock.release(); } catch (Throwable ignored) {}
        if (session != null) { session.setActive(false); session.release(); session = null; }
        if (inst == this) inst = null;
        super.onDestroy();
    }

    @Override public IBinder onBind(Intent it) { return null; }

    private void closeSvc() {
        try {
            if (session != null) session.setActive(false);
            if (Build.VERSION.SDK_INT >= 24) stopForeground(STOP_FOREGROUND_REMOVE);
            else stopForeground(true);
        } catch (Throwable ignored) {}
        stopSelf();
    }

    private void syncMeta() {
        if (session == null) return;
        MediaMetadata.Builder mb = new MediaMetadata.Builder()
            .putString(MediaMetadata.METADATA_KEY_TITLE, cTitle)
            .putString(MediaMetadata.METADATA_KEY_ARTIST, cArtist)
            .putLong(MediaMetadata.METADATA_KEY_DURATION, cDur);
        if (cArt != null) {
            mb.putBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART, cArt);
            mb.putBitmap(MediaMetadata.METADATA_KEY_ART, cArt);
        }
        session.setMetadata(mb.build());
        syncState();
    }

    private void syncState() {
        try {
            boolean keepAlive = cPlay || cP2pActive;
            if (wakeLock != null) {
                if (keepAlive && !wakeLock.isHeld()) wakeLock.acquire();
                else if (!keepAlive && wakeLock.isHeld()) wakeLock.release();
            }
            if (wifiLock != null) {
                if (cP2pActive && !wifiLock.isHeld()) wifiLock.acquire();
                else if (!cP2pActive && wifiLock.isHeld()) wifiLock.release();
            }
        } catch (Throwable ignored) {}
        if (session == null) return;
        int st = cPlay ? PlaybackState.STATE_PLAYING : PlaybackState.STATE_PAUSED;
        long acts = PlaybackState.ACTION_PLAY | PlaybackState.ACTION_PAUSE | PlaybackState.ACTION_PLAY_PAUSE

            | PlaybackState.ACTION_SKIP_TO_PREVIOUS | PlaybackState.ACTION_SKIP_TO_NEXT | PlaybackState.ACTION_REWIND | PlaybackState.ACTION_FAST_FORWARD | PlaybackState.ACTION_SEEK_TO | PlaybackState.ACTION_STOP;
        session.setPlaybackState(new PlaybackState.Builder()
            .setActions(acts).setState(st, cPos, cPlay ? cSpeed : 0f, SystemClock.elapsedRealtime())
            .addCustomAction(new PlaybackState.CustomAction.Builder("CLOSE", "Закрыть", android.R.drawable.ic_menu_close_clear_cancel).build()).build());
        session.setActive(true);

        Intent open = getPackageManager().getLaunchIntentForPackage(getPackageName());
        if (open == null) open = new Intent(this, NativeActivity.class);
        open.setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        PendingIntent cPi = PendingIntent.getActivity(this, 10, open, PendingIntent.FLAG_IMMUTABLE);

        Notification.Builder nb = Build.VERSION.SDK_INT >= 26 ? new Notification.Builder(this, CH_ID) : new Notification.Builder(this);
        int smallRes = getResources().getIdentifier("ic_stat_audiobook", "drawable", getPackageName());
        if (smallRes == 0) smallRes = android.R.drawable.ic_media_play;
        String subText = (!cPlay && cP2pActive) ? "Загрузка P2P..." : cArtist;
        nb.setSmallIcon(smallRes).setContentTitle(cTitle).setContentText(subText)
            .setContentIntent(cPi).setOngoing(cPlay || cP2pActive).setOnlyAlertOnce(true).setVisibility(Notification.VISIBILITY_PUBLIC)
            .addAction(new Notification.Action.Builder(android.R.drawable.ic_menu_close_clear_cancel, "Закрыть", cmdPi(7)).build())
            .addAction(new Notification.Action.Builder(android.R.drawable.ic_media_rew, "-15с", cmdPi(4)).build())
            .addAction(new Notification.Action.Builder(cPlay ? android.R.drawable.ic_media_pause : android.R.drawable.ic_media_play, cPlay ? "Пауза" : "Играть", cmdPi(3)).build())
            .addAction(new Notification.Action.Builder(android.R.drawable.ic_media_ff, "+15с", cmdPi(5)).build())
            .setStyle(new Notification.MediaStyle().setMediaSession(session.getSessionToken()).setShowActionsInCompactView(0, 1, 2, 3));
        if (cArt != null) nb.setLargeIcon(cArt);
        try {
            if (Build.VERSION.SDK_INT >= 29) {
                int fgsType = ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK | (cP2pActive ? ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC : 0);
                startForeground(NOTIF_ID, nb.build(), fgsType);
            } else {
                startForeground(NOTIF_ID, nb.build());
            }
        } catch (Throwable ignored) {}
    }

    private PendingIntent cmdPi(int code) {
        Intent it = new Intent(this, PlaybackService.class).setAction(ACT_CMD).putExtra("code", code);
        return PendingIntent.getService(this, code, it, PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);
    }

    private static Bitmap makeCover(Context ctx, byte[] b, String title) {
        if (b != null && b.length > 0) {
            try {
                BitmapFactory.Options o = new BitmapFactory.Options();
                o.inJustDecodeBounds = true;
                BitmapFactory.decodeByteArray(b, 0, b.length, o);
                int s = 1, m = Math.max(o.outWidth, o.outHeight);
                while (m / s > 512) s *= 2;
                BitmapFactory.Options d = new BitmapFactory.Options();
                d.inSampleSize = s;
                Bitmap bmp = BitmapFactory.decodeByteArray(b, 0, b.length, d);
                if (bmp != null) return bmp;
            } catch (Throwable ignored) {}
        }
        if (ctx != null) {
            try {
                int appRes = ctx.getResources().getIdentifier("ic_launcher_512", "drawable", ctx.getPackageName());
                if (appRes != 0) {
                    Bitmap iconBmp = BitmapFactory.decodeResource(ctx.getResources(), appRes);
                    if (iconBmp != null) return iconBmp;
                }
            } catch (Throwable ignored) {}
        }
        Bitmap bmp = Bitmap.createBitmap(256, 256, Bitmap.Config.ARGB_8888);
        Canvas c = new Canvas(bmp);
        c.drawColor(0xFF1E293B);
        Paint p = new Paint(Paint.ANTI_ALIAS_FLAG);
        p.setColor(0xFFE2E8F0);
        p.setTextSize(120f);
        p.setTextAlign(Paint.Align.CENTER);
        String ch = (title != null && !title.isEmpty()) ? title.substring(0, 1).toUpperCase() : "A";
        Rect r = new Rect();
        p.getTextBounds(ch, 0, ch.length(), r);
        c.drawText(ch, 128f, 128f + r.height() / 2f, p);
        return bmp;
    }
}
