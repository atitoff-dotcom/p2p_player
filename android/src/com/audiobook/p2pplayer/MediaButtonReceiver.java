package com.audiobook.p2pplayer;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.view.KeyEvent;

public class MediaButtonReceiver extends BroadcastReceiver {
    @Override
    public void onReceive(Context context, Intent intent) {
        if (intent == null || !Intent.ACTION_MEDIA_BUTTON.equals(intent.getAction())) return;
        KeyEvent ev = intent.getParcelableExtra(Intent.EXTRA_KEY_EVENT);
        if (ev == null || ev.getAction() != KeyEvent.ACTION_DOWN) return;
        int kc = ev.getKeyCode();
        if (kc == KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE || kc == KeyEvent.KEYCODE_HEADSETHOOK) {
            PlaybackService.dispatchAction(3, 0);
        } else if (kc == KeyEvent.KEYCODE_MEDIA_PLAY) {
            PlaybackService.dispatchAction(1, 0);
        } else if (kc == KeyEvent.KEYCODE_MEDIA_PAUSE) {
            PlaybackService.dispatchAction(2, 0);
        } else if (kc == KeyEvent.KEYCODE_MEDIA_REWIND || kc == KeyEvent.KEYCODE_MEDIA_PREVIOUS) {
            PlaybackService.dispatchAction(4, 0);
        } else if (kc == KeyEvent.KEYCODE_MEDIA_FAST_FORWARD || kc == KeyEvent.KEYCODE_MEDIA_NEXT) {
            PlaybackService.dispatchAction(5, 0);
        }
    }
}