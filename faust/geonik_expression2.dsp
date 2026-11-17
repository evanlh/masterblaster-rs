// Geonik's Expression 2 -- envelope-following resonant 4-pole low-pass ("wah-wah?")
// Clean-room port derived from oracle measurements only (no Buzz source consulted).
//
// Evidence (bmo oracle data, fitted with a C simulation of this DSP on development jobs):
//  * Drive: describe.json is (raw-64)*0.5 dB, a pure output gain; output hard-clipped at +/-1.
//  * Filter: two cascaded 2-pole low-passes with common cutoff; section A (damping 1) sits in a
//    positive feedback loop of gain LoRes/128; section B damping = 1 - HiRes/128.
//  * Cutoff = 7.45 * (FilterEnv_hz + 4.4) * envelope, FilterEnv_hz = raw*1000/128. The 4.4 Hz
//    offset is empirical (FilterEnv 0 still filters, with level-dependent cutoff).
//  * Envelope: |x| smoothed by a ~8.6 ms one-pole (this makes steady-state level independent of
//    Attack/Release), then an attack/release follower with tau = sqrt(floor^2 + (T/5.15)^2),
//    T = 5 ms * 10^(raw/20) (describe.json); floors 17.9 ms attack, 50 ms release.
//  * work_returns_false: an all-silent block (256 samples on a grid restarting each tick) freezes
//    state and outputs zero; emulated causally.
// Known gaps: very slow attacks (raw >= 53) rise with a more S-shaped curve than a single
// follower gives; FilterEnv 0 behaviour is only roughly modelled. Grade D (~31) at last run.
import("stdfaust.lib");
FENV_OFFSET_HZ = 4.4;
CUTOFF_GAIN = 7.45;
DETECTOR_SMOOTHING_S = 0.0086;
ATTACK_FLOOR_S = 0.0179;
RELEASE_FLOOR_S = 0.0502;
TIME_UNIT_DIVISOR = 5.15;
FIRST_SECTION_DAMPING = 1.0;
SILENCE_FLOOR_DAMPING = 0.002;

drive_raw = hslider("[0]Drive", 56, 0, 128, 1);
fenv_raw  = hslider("[1]Filter Env", 64, 0, 128, 1);
hi_raw    = hslider("[2]Hi Resonance", 64, 0, 128, 1);
lo_raw    = hslider("[3]Lo Resonance", 8, 0, 128, 1);
att_raw   = hslider("[4]Attack", 20, 0, 106, 1);
rel_raw   = hslider("[5]Release", 48, 0, 106, 1);

// masterblaster truncates raw -> 0..65535 -> slider; recover the integer
raw(s) = int(s + 0.01);

fs = 44100.0;
drive = pow(10.0, (raw(drive_raw) - 64.0) * 0.5 / 20.0);
fenv_hz = raw(fenv_raw) * 1000.0 / 128.0 + FENV_OFFSET_HZ;
fc_gain = CUTOFF_GAIN;
lo_k = raw(lo_raw) / 128.0;
damp_a = FIRST_SECTION_DAMPING;
damp_b = max(1.0 - raw(hi_raw) / 128.0, SILENCE_FLOOR_DAMPING);
quad(a, b) = sqrt(a * a + b * b);
// buzz time parameter: 5 ms * 10^(raw/20) (describe.json), follower time constant = that / divisor
buzz_time(r) = 0.005 * pow(10.0, raw(r) * 0.05);
rate(tau) = x / (1.0 + 0.5 * x) with { x = 1.0 / (fs * tau); };
c_det = rate(DETECTOR_SMOOTHING_S);
c_att = rate(quad(ATTACK_FLOOR_S, buzz_time(att_raw) / TIME_UNIT_DIVISOR));
c_rel = rate(quad(RELEASE_FLOOR_S, buzz_time(rel_raw) / TIME_UNIT_DIVISOR));

// block position from ma.BS (restarts when the block size changes)
blk_pos = pos ~ _ with {
    pos(p) = select2(restart, p + 1, 0)
    with { restart = ((p + 1) >= ma.BS) | (ma.BS != ma.BS'); };
};
newblock = (blk_pos == 0);

// one sample; first 6 arguments are the previous state (smoothed |x|, env, A band/low, B band/low)
core(sm0, e0, a10, a20, b10, b20, x, act) = sm_n, e_n, a1_n, a2_n, b1_n, b2_n, y
with {
    sm_n = select2(act, sm0, sm0 + c_det * (abs(x) - sm0));
    e_n = select2(act, e0, e0 + select2(sm_n > e0, c_rel, c_att) * (sm_n - e0));
    fc = min(fenv_hz * fc_gain * e_n, 0.2 * fs);
    f = 2.0 * sin(ma.PI * fc / fs);
    // section A with positive feedback of its own low-pass output
    lpa = a20 + f * a10;
    hpa = x + lo_k * lpa - lpa - damp_a * a10;
    a1_n = select2(act, a10, a10 + f * hpa);
    a2_n = select2(act, a20, lpa);
    // section B
    lpb = b20 + f * b10;
    hpb = lpa - lpb - damp_b * b10;
    b1_n = select2(act, b10, b10 + f * hpb);
    b2_n = select2(act, b20, lpb);
    y = act * max(-1.0, min(1.0, lpb * drive));
};

// "any non-zero input so far in this block"
active(x, nb) = loop ~ _ with { loop(p) = (p * (1.0 - nb)) | 1.0 * (abs(x) > 0.0) | 0 ; };

machine(x) = (x, act) : (core ~ si.bus(6)) : (!,!,!,!,!,!,_)
with { act = active(x, newblock); };

process = machine, machine;
