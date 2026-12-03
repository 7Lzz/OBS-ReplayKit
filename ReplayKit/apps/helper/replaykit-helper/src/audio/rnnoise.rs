#![allow(clippy::needless_range_loop, clippy::neg_cmp_op_on_partial_ord)]
// pure rust port of rnnoise (xiph, bsd-3-clause)
use std::sync::OnceLock;

pub const FRAME_SIZE: usize = 480;

const WINDOW_SIZE: usize = 2 * FRAME_SIZE;
const FREQ_SIZE: usize = FRAME_SIZE + 1;
const PITCH_MIN_PERIOD: usize = 60;
const PITCH_MAX_PERIOD: usize = 768;
const PITCH_FRAME_SIZE: usize = 960;
const PITCH_BUF_SIZE: usize = PITCH_MAX_PERIOD + PITCH_FRAME_SIZE;
const NB_BANDS: usize = 22;
const CEPS_MEM: usize = 8;
const NB_DELTA_CEPS: usize = 6;
const NB_FEATURES: usize = NB_BANDS + 3 * NB_DELTA_CEPS + 2;

const BAND_EDGES: [usize; NB_BANDS] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 34, 40, 48, 60, 78, 100,
];
const SECOND_CHECK: [i32; 16] = [0, 0, 3, 2, 3, 2, 5, 2, 3, 2, 3, 2, 5, 2, 3, 2];

const WEIGHTS_SCALE: f32 = 1.0 / 256.0;
const ACTIVATION_TANH: i32 = 0;
const ACTIVATION_SIGMOID: i32 = 1;
const ACTIVATION_RELU: i32 = 2;
const EXPECTED_MODEL_BYTES: usize = 87_503;

const MODEL_BYTES: &[u8] = include_bytes!("../../rnnoise/rnnoise_model.bin");

const TANSIG: [f32; 201] = [
    0.000000, 0.039979, 0.079830, 0.119427, 0.158649, 0.197375, 0.235496, 0.272905,
    0.309507, 0.345214, 0.379949, 0.413644, 0.446244, 0.477700, 0.507977, 0.537050,
    0.564900, 0.591519, 0.616909, 0.641077, 0.664037, 0.685809, 0.706419, 0.725897,
    0.744277, 0.761594, 0.777888, 0.793199, 0.807569, 0.821040, 0.833655, 0.845456,
    0.856485, 0.866784, 0.876393, 0.885352, 0.893698, 0.901468, 0.908698, 0.915420,
    0.921669, 0.927473, 0.932862, 0.937863, 0.942503, 0.946806, 0.950795, 0.954492,
    0.957917, 0.961090, 0.964028, 0.966747, 0.969265, 0.971594, 0.973749, 0.975743,
    0.977587, 0.979293, 0.980869, 0.982327, 0.983675, 0.984921, 0.986072, 0.987136,
    0.988119, 0.989027, 0.989867, 0.990642, 0.991359, 0.992020, 0.992631, 0.993196,
    0.993718, 0.994199, 0.994644, 0.995055, 0.995434, 0.995784, 0.996108, 0.996407,
    0.996682, 0.996937, 0.997172, 0.997389, 0.997590, 0.997775, 0.997946, 0.998104,
    0.998249, 0.998384, 0.998508, 0.998623, 0.998728, 0.998826, 0.998916, 0.999000,
    0.999076, 0.999147, 0.999213, 0.999273, 0.999329, 0.999381, 0.999428, 0.999472,
    0.999513, 0.999550, 0.999585, 0.999617, 0.999646, 0.999673, 0.999699, 0.999722,
    0.999743, 0.999763, 0.999781, 0.999798, 0.999813, 0.999828, 0.999841, 0.999853,
    0.999865, 0.999875, 0.999885, 0.999893, 0.999902, 0.999909, 0.999916, 0.999923,
    0.999929, 0.999934, 0.999939, 0.999944, 0.999948, 0.999952, 0.999956, 0.999959,
    0.999962, 0.999965, 0.999968, 0.999970, 0.999973, 0.999975, 0.999977, 0.999978,
    0.999980, 0.999982, 0.999983, 0.999984, 0.999986, 0.999987, 0.999988, 0.999989,
    0.999990, 0.999990, 0.999991, 0.999992, 0.999992, 0.999993, 0.999994, 0.999994,
    0.999994, 0.999995, 0.999995, 0.999996, 0.999996, 0.999996, 0.999997, 0.999997,
    0.999997, 0.999997, 0.999997, 0.999998, 0.999998, 0.999998, 0.999998, 0.999998,
    0.999998, 0.999999, 0.999999, 0.999999, 0.999999, 0.999999, 0.999999, 0.999999,
    0.999999, 0.999999, 0.999999, 0.999999, 0.999999, 0.999999, 1.000000, 1.000000,
    1.000000, 1.000000, 1.000000, 1.000000, 1.000000, 1.000000, 1.000000, 1.000000,
    1.000000,
];

fn half_window() -> &'static [f32; FRAME_SIZE] {
    static TABLE: OnceLock<[f32; FRAME_SIZE]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut w = [0.0f32; FRAME_SIZE];
        for (i, slot) in w.iter_mut().enumerate() {
            let s = (0.5 * std::f64::consts::PI * (i as f64 + 0.5) / FRAME_SIZE as f64).sin();
            *slot = (0.5 * std::f64::consts::PI * s * s).sin() as f32;
        }
        w
    })
}

fn dct_table() -> &'static [f32; NB_BANDS * NB_BANDS] {
    static TABLE: OnceLock<[f32; NB_BANDS * NB_BANDS]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut t = [0.0f32; NB_BANDS * NB_BANDS];
        let inv_sqrt2 = 0.5f64.sqrt() as f32;
        for i in 0..NB_BANDS {
            for j in 0..NB_BANDS {
                let mut v = ((i as f64 + 0.5) * j as f64 * std::f64::consts::PI / NB_BANDS as f64).cos() as f32;
                if j == 0 {
                    v *= inv_sqrt2;
                }
                t[i * NB_BANDS + j] = v;
            }
        }
        t
    })
}

struct DenseLayer {
    inputs: usize,
    neurons: usize,
    activation: i32,
    bias: Vec<f32>,
    weights: Vec<f32>,
}

struct GruLayer {
    inputs: usize,
    neurons: usize,
    activation: i32,
    bias: Vec<f32>,
    input_weights: Vec<f32>,
    recurrent_weights: Vec<f32>,
}

struct RnnoiseModel {
    input_dense: DenseLayer,
    vad_gru: GruLayer,
    noise_gru: GruLayer,
    denoise_gru: GruLayer,
    denoise_output: DenseLayer,
    vad_output: DenseLayer,
}

impl RnnoiseModel {
    fn get() -> &'static Self {
        static MODEL: OnceLock<RnnoiseModel> = OnceLock::new();
        MODEL.get_or_init(|| {
            assert_eq!(
                MODEL_BYTES.len(),
                EXPECTED_MODEL_BYTES,
                "rnnoise model blob has unexpected size"
            );
            let mut at = 0usize;
            let input_dense = Self::read_dense(MODEL_BYTES, &mut at, 42, 24, ACTIVATION_TANH);
            let vad_gru = Self::read_gru(MODEL_BYTES, &mut at, 24, 24, ACTIVATION_RELU);
            let noise_gru = Self::read_gru(MODEL_BYTES, &mut at, 90, 48, ACTIVATION_RELU);
            let denoise_gru = Self::read_gru(MODEL_BYTES, &mut at, 114, 96, ACTIVATION_RELU);
            let denoise_output = Self::read_dense(MODEL_BYTES, &mut at, 96, 22, ACTIVATION_SIGMOID);
            let vad_output = Self::read_dense(MODEL_BYTES, &mut at, 24, 1, ACTIVATION_SIGMOID);
            assert_eq!(at, EXPECTED_MODEL_BYTES, "rnnoise model did not consume all bytes");
            RnnoiseModel {
                input_dense,
                vad_gru,
                noise_gru,
                denoise_gru,
                denoise_output,
                vad_output,
            }
        })
    }

    fn read_dense(blob: &[u8], at: &mut usize, inputs: usize, neurons: usize, activation: i32) -> DenseLayer {
        let mut weights = vec![0.0f32; inputs * neurons];
        let mut bias = vec![0.0f32; neurons];
        for i in 0..neurons {
            for j in 0..inputs {
                weights[i * inputs + j] = (blob[*at + j * neurons + i] as i8) as f32;
            }
        }
        *at += inputs * neurons;
        for (i, b) in bias.iter_mut().enumerate() {
            *b = (blob[*at + i] as i8) as f32;
        }
        *at += neurons;
        DenseLayer {
            inputs,
            neurons,
            activation,
            bias,
            weights,
        }
    }

    fn read_gru(blob: &[u8], at: &mut usize, inputs: usize, neurons: usize, activation: i32) -> GruLayer {
        let mut input_weights = vec![0.0f32; 3 * neurons * inputs];
        let mut recurrent_weights = vec![0.0f32; 3 * neurons * neurons];
        let mut bias = vec![0.0f32; 3 * neurons];
        let stride = 3 * neurons;
        for gate in 0..3 {
            for i in 0..neurons {
                for j in 0..inputs {
                    input_weights[(gate * neurons + i) * inputs + j] =
                        (blob[*at + gate * neurons + j * stride + i] as i8) as f32;
                }
            }
        }
        *at += 3 * neurons * inputs;
        for gate in 0..3 {
            for i in 0..neurons {
                for j in 0..neurons {
                    recurrent_weights[(gate * neurons + i) * neurons + j] =
                        (blob[*at + gate * neurons + j * stride + i] as i8) as f32;
                }
            }
        }
        *at += 3 * neurons * neurons;
        for (i, b) in bias.iter_mut().enumerate() {
            *b = (blob[*at + i] as i8) as f32;
        }
        *at += 3 * neurons;
        GruLayer {
            inputs,
            neurons,
            activation,
            bias,
            input_weights,
            recurrent_weights,
        }
    }
}

// 960 point complex fft scaled by 1/960 using 4*4*4*3*5 decimation in time
struct RnnoiseFft {
    in_re: [f32; WINDOW_SIZE],
    in_im: [f32; WINDOW_SIZE],
    out_re: [f32; WINDOW_SIZE],
    out_im: [f32; WINDOW_SIZE],
}

struct FftTwiddles {
    tw_re: [Vec<f32>; 5],
    tw_im: [Vec<f32>; 5],
}

const FFT_FACTORS: [usize; 5] = [4, 4, 4, 3, 5];
const SIN60: f32 = 0.866_025_4;
const COS_A: f32 = 0.309_017;
const COS_B: f32 = -0.809_017;
const SIN_A: f32 = 0.951_056_54;
const SIN_B: f32 = 0.587_785_24;

fn fft_twiddles() -> &'static FftTwiddles {
    static TW: OnceLock<FftTwiddles> = OnceLock::new();
    TW.get_or_init(|| {
        let mut tw_re: [Vec<f32>; 5] = Default::default();
        let mut tw_im: [Vec<f32>; 5] = Default::default();
        let mut n = WINDOW_SIZE;
        for (level, &p) in FFT_FACTORS.iter().enumerate() {
            let m = n / p;
            let mut re = vec![0.0f32; p * m];
            let mut im = vec![0.0f32; p * m];
            for r in 0..p {
                for k in 0..m {
                    let angle = -2.0 * std::f64::consts::PI * (r * k) as f64 / n as f64;
                    re[r * m + k] = angle.cos() as f32;
                    im[r * m + k] = angle.sin() as f32;
                }
            }
            tw_re[level] = re;
            tw_im[level] = im;
            n = m;
        }
        FftTwiddles { tw_re, tw_im }
    })
}

impl RnnoiseFft {
    fn new() -> Self {
        Self {
            in_re: [0.0; WINDOW_SIZE],
            in_im: [0.0; WINDOW_SIZE],
            out_re: [0.0; WINDOW_SIZE],
            out_im: [0.0; WINDOW_SIZE],
        }
    }

    fn forward(&mut self, input: &[f32; WINDOW_SIZE]) {
        self.in_re.copy_from_slice(input);
        self.in_im.fill(0.0);
        self.forward_prepared();
    }

    fn forward_prepared(&mut self) {
        self.recurse(0, 0, 1, 0, WINDOW_SIZE);
        let scale = 1.0f32 / WINDOW_SIZE as f32;
        for i in 0..WINDOW_SIZE {
            self.out_re[i] *= scale;
            self.out_im[i] *= scale;
        }
    }

    fn recurse(&mut self, level: usize, in_off: usize, in_stride: usize, out_off: usize, n: usize) {
        if n == 1 {
            self.out_re[out_off] = self.in_re[in_off];
            self.out_im[out_off] = self.in_im[in_off];
            return;
        }
        let p = FFT_FACTORS[level];
        let m = n / p;
        for r in 0..p {
            self.recurse(level + 1, in_off + r * in_stride, in_stride * p, out_off + r * m, m);
        }
        self.combine(level, out_off, p, m);
    }

    fn combine(&mut self, level: usize, out_off: usize, p: usize, m: usize) {
        let tw = fft_twiddles();
        let twr = &tw.tw_re[level];
        let twi = &tw.tw_im[level];
        let re = &mut self.out_re;
        let im = &mut self.out_im;
        for k in 0..m {
            let i0 = out_off + k;
            let i1 = i0 + m;
            let i2 = i1 + m;
            let t0r = re[i0];
            let t0i = im[i0];
            let t1r = re[i1] * twr[m + k] - im[i1] * twi[m + k];
            let t1i = re[i1] * twi[m + k] + im[i1] * twr[m + k];
            let t2r = re[i2] * twr[2 * m + k] - im[i2] * twi[2 * m + k];
            let t2i = re[i2] * twi[2 * m + k] + im[i2] * twr[2 * m + k];
            if p == 3 {
                let sr = t1r + t2r;
                let si = t1i + t2i;
                let dr = t1r - t2r;
                let di = t1i - t2i;
                let mr = t0r - 0.5 * sr;
                let mi = t0i - 0.5 * si;
                re[i0] = t0r + sr;
                im[i0] = t0i + si;
                re[i1] = mr + SIN60 * di;
                im[i1] = mi - SIN60 * dr;
                re[i2] = mr - SIN60 * di;
                im[i2] = mi + SIN60 * dr;
                continue;
            }
            let i3 = i2 + m;
            let t3r = re[i3] * twr[3 * m + k] - im[i3] * twi[3 * m + k];
            let t3i = re[i3] * twi[3 * m + k] + im[i3] * twr[3 * m + k];
            if p == 4 {
                let ar = t0r + t2r;
                let ai = t0i + t2i;
                let br = t0r - t2r;
                let bi = t0i - t2i;
                let cr = t1r + t3r;
                let ci = t1i + t3i;
                let dr = t1r - t3r;
                let di = t1i - t3i;
                re[i0] = ar + cr;
                im[i0] = ai + ci;
                re[i2] = ar - cr;
                im[i2] = ai - ci;
                re[i1] = br + di;
                im[i1] = bi - dr;
                re[i3] = br - di;
                im[i3] = bi + dr;
                continue;
            }
            let i4 = i3 + m;
            let t4r = re[i4] * twr[4 * m + k] - im[i4] * twi[4 * m + k];
            let t4i = re[i4] * twi[4 * m + k] + im[i4] * twr[4 * m + k];
            let s1r = t1r + t4r;
            let s1i = t1i + t4i;
            let d1r = t1r - t4r;
            let d1i = t1i - t4i;
            let s2r = t2r + t3r;
            let s2i = t2i + t3i;
            let d2r = t2r - t3r;
            let d2i = t2i - t3i;
            re[i0] = t0r + s1r + s2r;
            im[i0] = t0i + s1i + s2i;
            let a1r = t0r + COS_A * s1r + COS_B * s2r;
            let a1i = t0i + COS_A * s1i + COS_B * s2i;
            let a2r = t0r + COS_B * s1r + COS_A * s2r;
            let a2i = t0i + COS_B * s1i + COS_A * s2i;
            let u1r = SIN_A * d1r + SIN_B * d2r;
            let u1i = SIN_A * d1i + SIN_B * d2i;
            let u2r = SIN_B * d1r - SIN_A * d2r;
            let u2i = SIN_B * d1i - SIN_A * d2i;
            re[i1] = a1r + u1i;
            im[i1] = a1i - u1r;
            re[i4] = a1r - u1i;
            im[i4] = a1i + u1r;
            re[i2] = a2r + u2i;
            im[i2] = a2i - u2r;
            re[i3] = a2r - u2i;
            im[i3] = a2i + u2r;
        }
    }
}

pub struct Rnnoise {
    fft: RnnoiseFft,
    analysis_mem: [f32; FRAME_SIZE],
    cepstral_mem: [[f32; NB_BANDS]; CEPS_MEM],
    synthesis_mem: [f32; FRAME_SIZE],
    pitch_buf: [f32; PITCH_BUF_SIZE],
    mem_hp_x: [f32; 2],
    last_gain: [f32; NB_BANDS],
    vad_gru_state: [f32; 24],
    noise_gru_state: [f32; 48],
    denoise_gru_state: [f32; 96],
    mem_id: usize,
    last_pitch_gain: f32,
    last_period: i32,

    x_re: [f32; FREQ_SIZE],
    x_im: [f32; FREQ_SIZE],
    p_re: [f32; FREQ_SIZE],
    p_im: [f32; FREQ_SIZE],
    windowed: [f32; WINDOW_SIZE],
    pitch_window: [f32; WINDOW_SIZE],
    hp: [f32; FRAME_SIZE],
    ex: [f32; NB_BANDS],
    ep: [f32; NB_BANDS],
    exp: [f32; NB_BANDS],
    ly: [f32; NB_BANDS],
    features: [f32; NB_FEATURES],
    gains: [f32; NB_BANDS],
    band_gain: [f32; FREQ_SIZE],
    tmp_bands: [f32; NB_BANDS],
    ratio: [f32; NB_BANDS],
    norm: [f32; NB_BANDS],
    new_e: [f32; NB_BANDS],
    ratio_gain: [f32; FREQ_SIZE],
    norm_gain: [f32; FREQ_SIZE],
    pitch_down: [f32; PITCH_BUF_SIZE >> 1],
    yy_lookup: [f32; PITCH_MAX_PERIOD / 2 + 1],
    x_lp4: [f32; PITCH_FRAME_SIZE >> 2],
    y_lp4: [f32; (PITCH_FRAME_SIZE + PITCH_MAX_PERIOD - 3 * PITCH_MIN_PERIOD) >> 2],
    xcorr: [f32; (PITCH_MAX_PERIOD - 3 * PITCH_MIN_PERIOD) >> 1],
    ac: [f32; 5],
    lpc: [f32; 4],
    lpc2: [f32; 5],
    dense_out: [f32; 24],
    noise_input: [f32; 90],
    denoise_input: [f32; 114],
    gru_z: [f32; 96],
    gru_r: [f32; 96],
    gru_h: [f32; 96],
    vad_out: [f32; 1],
}

impl Default for Rnnoise {
    fn default() -> Self {
        Self::new()
    }
}

impl Rnnoise {
    pub fn new() -> Self {
        let _ = RnnoiseModel::get();
        let _ = half_window();
        let _ = dct_table();
        let _ = fft_twiddles();
        Self {
            fft: RnnoiseFft::new(),
            analysis_mem: [0.0; FRAME_SIZE],
            cepstral_mem: [[0.0; NB_BANDS]; CEPS_MEM],
            synthesis_mem: [0.0; FRAME_SIZE],
            pitch_buf: [0.0; PITCH_BUF_SIZE],
            mem_hp_x: [0.0; 2],
            last_gain: [0.0; NB_BANDS],
            vad_gru_state: [0.0; 24],
            noise_gru_state: [0.0; 48],
            denoise_gru_state: [0.0; 96],
            mem_id: 0,
            last_pitch_gain: 0.0,
            last_period: 0,
            x_re: [0.0; FREQ_SIZE],
            x_im: [0.0; FREQ_SIZE],
            p_re: [0.0; FREQ_SIZE],
            p_im: [0.0; FREQ_SIZE],
            windowed: [0.0; WINDOW_SIZE],
            pitch_window: [0.0; WINDOW_SIZE],
            hp: [0.0; FRAME_SIZE],
            ex: [0.0; NB_BANDS],
            ep: [0.0; NB_BANDS],
            exp: [0.0; NB_BANDS],
            ly: [0.0; NB_BANDS],
            features: [0.0; NB_FEATURES],
            gains: [0.0; NB_BANDS],
            band_gain: [0.0; FREQ_SIZE],
            tmp_bands: [0.0; NB_BANDS],
            ratio: [0.0; NB_BANDS],
            norm: [0.0; NB_BANDS],
            new_e: [0.0; NB_BANDS],
            ratio_gain: [0.0; FREQ_SIZE],
            norm_gain: [0.0; FREQ_SIZE],
            pitch_down: [0.0; PITCH_BUF_SIZE >> 1],
            yy_lookup: [0.0; PITCH_MAX_PERIOD / 2 + 1],
            x_lp4: [0.0; PITCH_FRAME_SIZE >> 2],
            y_lp4: [0.0; (PITCH_FRAME_SIZE + PITCH_MAX_PERIOD - 3 * PITCH_MIN_PERIOD) >> 2],
            xcorr: [0.0; (PITCH_MAX_PERIOD - 3 * PITCH_MIN_PERIOD) >> 1],
            ac: [0.0; 5],
            lpc: [0.0; 4],
            lpc2: [0.0; 5],
            dense_out: [0.0; 24],
            noise_input: [0.0; 90],
            denoise_input: [0.0; 114],
            gru_z: [0.0; 96],
            gru_r: [0.0; 96],
            gru_h: [0.0; 96],
            vad_out: [0.0; 1],
        }
    }

    // runs one 10 ms frame (480 samples at 48 khz on the 16 bit scale) in place and returns voice probability
    pub fn process_frame(&mut self, frame: &mut [f32]) -> f32 {
        debug_assert!(frame.len() >= FRAME_SIZE);
        biquad(&mut self.hp, &mut self.mem_hp_x, &frame[..FRAME_SIZE]);
        let silence = self.compute_frame_features();
        let mut vad = 0.0f32;
        if !silence {
            self.compute_rnn();
            vad = self.vad_out[0];
            self.pitch_filter();
            for i in 0..NB_BANDS {
                let g = self.gains[i].max(0.6 * self.last_gain[i]);
                self.gains[i] = g;
                self.last_gain[i] = g;
            }
            interp_band_gain(&mut self.band_gain, &self.gains);
            for i in 0..FREQ_SIZE {
                self.x_re[i] *= self.band_gain[i];
                self.x_im[i] *= self.band_gain[i];
            }
        }
        self.frame_synthesis(&mut frame[..FRAME_SIZE]);
        vad
    }

    fn forward_transform(&mut self, input: &[f32; WINDOW_SIZE], out_re: &mut [f32; FREQ_SIZE], out_im: &mut [f32; FREQ_SIZE]) {
        self.fft.forward(input);
        out_re.copy_from_slice(&self.fft.out_re[..FREQ_SIZE]);
        out_im.copy_from_slice(&self.fft.out_im[..FREQ_SIZE]);
    }

    fn inverse_transform(&mut self) {
        for i in 0..FREQ_SIZE {
            self.fft.in_re[i] = self.x_re[i];
            self.fft.in_im[i] = self.x_im[i];
        }
        for i in FREQ_SIZE..WINDOW_SIZE {
            self.fft.in_re[i] = self.fft.in_re[WINDOW_SIZE - i];
            self.fft.in_im[i] = -self.fft.in_im[WINDOW_SIZE - i];
        }
        self.fft.forward_prepared();
        self.windowed[0] = WINDOW_SIZE as f32 * self.fft.out_re[0];
        for i in 1..WINDOW_SIZE {
            self.windowed[i] = WINDOW_SIZE as f32 * self.fft.out_re[WINDOW_SIZE - i];
        }
    }

    fn frame_analysis(&mut self) {
        self.windowed[..FRAME_SIZE].copy_from_slice(&self.analysis_mem);
        self.windowed[FRAME_SIZE..WINDOW_SIZE].copy_from_slice(&self.hp);
        self.analysis_mem.copy_from_slice(&self.hp);
        apply_window(&mut self.windowed);
        let mut x_re = [0.0f32; FREQ_SIZE];
        let mut x_im = [0.0f32; FREQ_SIZE];
        let w = self.windowed;
        self.forward_transform(&w, &mut x_re, &mut x_im);
        self.x_re = x_re;
        self.x_im = x_im;
        compute_band_energy(&mut self.ex, &self.x_re, &self.x_im);
    }

    fn compute_frame_features(&mut self) -> bool {
        let mut e = 0.0f32;
        let mut spec_variability = 0.0f32;

        self.frame_analysis();
        self.pitch_buf.copy_within(FRAME_SIZE..PITCH_BUF_SIZE, 0);
        self.pitch_buf[PITCH_BUF_SIZE - FRAME_SIZE..PITCH_BUF_SIZE].copy_from_slice(&self.hp);
        self.pitch_downsample();
        let mut pitch_index = self.pitch_search(
            PITCH_MAX_PERIOD >> 1,
            PITCH_FRAME_SIZE,
            PITCH_MAX_PERIOD - 3 * PITCH_MIN_PERIOD,
        );
        pitch_index = PITCH_MAX_PERIOD as i32 - pitch_index;

        let gain = self.remove_doubling(
            PITCH_MAX_PERIOD as i32,
            PITCH_MIN_PERIOD as i32,
            PITCH_FRAME_SIZE as i32,
            &mut pitch_index,
            self.last_period,
            self.last_pitch_gain,
        );
        self.last_period = pitch_index;
        self.last_pitch_gain = gain;
        let start = (PITCH_BUF_SIZE - WINDOW_SIZE) as i32 - pitch_index;
        for i in 0..WINDOW_SIZE {
            self.pitch_window[i] = self.pitch_buf[(start + i as i32) as usize];
        }
        apply_window(&mut self.pitch_window);
        let pw = self.pitch_window;
        let mut p_re = [0.0f32; FREQ_SIZE];
        let mut p_im = [0.0f32; FREQ_SIZE];
        self.forward_transform(&pw, &mut p_re, &mut p_im);
        self.p_re = p_re;
        self.p_im = p_im;
        compute_band_energy(&mut self.ep, &self.p_re, &self.p_im);
        compute_band_corr(&mut self.exp, &self.x_re, &self.x_im, &self.p_re, &self.p_im);
        for i in 0..NB_BANDS {
            self.exp[i] = (self.exp[i] as f64 / (0.001 + (self.ex[i] * self.ep[i]) as f64).sqrt()) as f32;
        }
        dct(&mut self.tmp_bands, &self.exp);
        for i in 0..NB_DELTA_CEPS {
            self.features[NB_BANDS + 2 * NB_DELTA_CEPS + i] = self.tmp_bands[i];
        }
        self.features[NB_BANDS + 2 * NB_DELTA_CEPS] -= 1.3;
        self.features[NB_BANDS + 2 * NB_DELTA_CEPS + 1] -= 0.9;
        self.features[NB_BANDS + 3 * NB_DELTA_CEPS] = (0.01 * (pitch_index - 300) as f64) as f32;

        let mut log_max = -2.0f32;
        let mut follow = -2.0f32;
        for i in 0..NB_BANDS {
            self.ly[i] = (1e-2 + self.ex[i] as f64).log10() as f32;
            let mut inner = follow as f64 - 1.5;
            if (self.ly[i] as f64) > inner {
                inner = self.ly[i] as f64;
            }
            let mut outer = log_max as f64 - 7.0;
            if inner > outer {
                outer = inner;
            }
            self.ly[i] = outer as f32;
            log_max = log_max.max(self.ly[i]);
            let lagged = follow as f64 - 1.5;
            follow = (if lagged > self.ly[i] as f64 { lagged } else { self.ly[i] as f64 }) as f32;
            e += self.ex[i];
        }
        if (e as f64) < 0.04 {
            self.features.fill(0.0);
            return true;
        }
        dct(&mut self.features[..NB_BANDS], &self.ly);
        self.features[0] -= 12.0;
        self.features[1] -= 4.0;
        let id0 = self.mem_id;
        let id1 = if id0 < 1 { CEPS_MEM + id0 - 1 } else { id0 - 1 };
        let id2 = if id0 < 2 { CEPS_MEM + id0 - 2 } else { id0 - 2 };
        self.cepstral_mem[id0].copy_from_slice(&self.features[..NB_BANDS]);
        self.mem_id += 1;
        for i in 0..NB_DELTA_CEPS {
            let c0 = self.cepstral_mem[id0][i];
            let c1 = self.cepstral_mem[id1][i];
            let c2 = self.cepstral_mem[id2][i];
            self.features[i] = c0 + c1 + c2;
            self.features[NB_BANDS + i] = c0 - c2;
            self.features[NB_BANDS + NB_DELTA_CEPS + i] = c0 - 2.0 * c1 + c2;
        }
        if self.mem_id == CEPS_MEM {
            self.mem_id = 0;
        }
        for i in 0..CEPS_MEM {
            let mut min_dist = 1e15f32;
            for j in 0..CEPS_MEM {
                let mut dist = 0.0f32;
                for k in 0..NB_BANDS {
                    let tmp = self.cepstral_mem[i][k] - self.cepstral_mem[j][k];
                    dist += tmp * tmp;
                }
                if j != i {
                    min_dist = min_dist.min(dist);
                }
            }
            spec_variability += min_dist;
        }
        self.features[NB_BANDS + 3 * NB_DELTA_CEPS + 1] =
            (spec_variability as f64 / CEPS_MEM as f64 - 2.1) as f32;
        false
    }

    fn frame_synthesis(&mut self, output: &mut [f32]) {
        self.inverse_transform();
        apply_window(&mut self.windowed);
        for i in 0..FRAME_SIZE {
            output[i] = self.windowed[i] + self.synthesis_mem[i];
        }
        self.synthesis_mem.copy_from_slice(&self.windowed[FRAME_SIZE..WINDOW_SIZE]);
    }

    fn pitch_filter(&mut self) {
        for i in 0..NB_BANDS {
            let gi = self.gains[i];
            let ei = self.exp[i];
            if ei > gi {
                self.ratio[i] = 1.0;
            } else {
                let num = (ei * ei * (1.0 - gi * gi)) as f64;
                let den = 0.001 + (gi * gi * (1.0 - ei * ei)) as f64;
                self.ratio[i] = (num / den) as f32;
            }
            self.ratio[i] = (self.ratio[i].clamp(0.0, 1.0) as f64).sqrt() as f32;
            self.ratio[i] *= (self.ex[i] as f64 / (1e-8 + self.ep[i] as f64)).sqrt() as f32;
        }
        interp_band_gain(&mut self.ratio_gain, &self.ratio);
        for i in 0..FREQ_SIZE {
            self.x_re[i] += self.ratio_gain[i] * self.p_re[i];
            self.x_im[i] += self.ratio_gain[i] * self.p_im[i];
        }
        compute_band_energy(&mut self.new_e, &self.x_re, &self.x_im);
        for i in 0..NB_BANDS {
            self.norm[i] = (self.ex[i] as f64 / (1e-8 + self.new_e[i] as f64)).sqrt() as f32;
        }
        interp_band_gain(&mut self.norm_gain, &self.norm);
        for i in 0..FREQ_SIZE {
            self.x_re[i] *= self.norm_gain[i];
            self.x_im[i] *= self.norm_gain[i];
        }
    }

    fn pitch_downsample(&mut self) {
        let n = PITCH_BUF_SIZE >> 1;
        let x = &self.pitch_buf;
        let x_lp = &mut self.pitch_down;
        for i in 1..n {
            x_lp[i] = 0.5 * (0.5 * (x[2 * i - 1] + x[2 * i + 1]) + x[2 * i]);
        }
        x_lp[0] = 0.5 * (0.5 * x[1] + x[0]);

        let fast_n = n - 4;
        for k in 0..=4 {
            let mut sum = inner_prod(x_lp, 0, x_lp, k, fast_n);
            let mut d = 0.0f32;
            for i in (k + fast_n)..n {
                d += x_lp[i] * x_lp[i - k];
            }
            sum += d;
            self.ac[k] = sum;
        }
        self.ac[0] *= 1.0001;
        for i in 1..=4 {
            let f = 0.008 * i as f32;
            self.ac[i] -= self.ac[i] * f * f;
        }

        celt_lpc(&mut self.lpc, &self.ac, 4);
        let mut tmp = 1.0f32;
        for i in 0..4 {
            tmp *= 0.9;
            self.lpc[i] *= tmp;
        }
        let c1 = 0.8f32;
        self.lpc2[0] = self.lpc[0] + 0.8;
        self.lpc2[1] = self.lpc[1] + c1 * self.lpc[0];
        self.lpc2[2] = self.lpc[2] + c1 * self.lpc[1];
        self.lpc2[3] = self.lpc[3] + c1 * self.lpc[2];
        self.lpc2[4] = c1 * self.lpc[3];

        let (mut mem0, mut mem1, mut mem2, mut mem3, mut mem4) = (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
        for slot in x_lp.iter_mut().take(n) {
            let cur = *slot;
            let mut sum = cur;
            sum += self.lpc2[0] * mem0;
            sum += self.lpc2[1] * mem1;
            sum += self.lpc2[2] * mem2;
            sum += self.lpc2[3] * mem3;
            sum += self.lpc2[4] * mem4;
            mem4 = mem3;
            mem3 = mem2;
            mem2 = mem1;
            mem1 = mem0;
            mem0 = cur;
            *slot = sum;
        }
    }

    fn pitch_search(&mut self, x_off: usize, len: usize, max_pitch: usize) -> i32 {
        let lag = len + max_pitch;
        for j in 0..(len >> 2) {
            self.x_lp4[j] = self.pitch_down[x_off + 2 * j];
        }
        for j in 0..(lag >> 2) {
            self.y_lp4[j] = self.pitch_down[2 * j];
        }
        for i in 0..(max_pitch >> 2) {
            self.xcorr[i] = inner_prod(&self.x_lp4, 0, &self.y_lp4, i, len >> 2);
        }
        let (best0, best1) = find_best_pitch(&self.xcorr, &self.y_lp4, len >> 2, max_pitch >> 2);

        for i in 0..(max_pitch >> 1) {
            self.xcorr[i] = 0.0;
            if (i as i32 - 2 * best0 as i32).abs() > 2 && (i as i32 - 2 * best1 as i32).abs() > 2 {
                continue;
            }
            let sum = inner_prod(&self.pitch_down, x_off, &self.pitch_down, i, len >> 1);
            self.xcorr[i] = sum.max(-1.0);
        }
        let (best0, _) = find_best_pitch(&self.xcorr, &self.pitch_down, len >> 1, max_pitch >> 1);

        let offset = if best0 > 0 && best0 < (max_pitch >> 1) - 1 {
            let a = self.xcorr[best0 - 1];
            let b = self.xcorr[best0];
            let c = self.xcorr[best0 + 1];
            if (c - a) > 0.7 * (b - a) {
                1
            } else if (a - c) > 0.7 * (b - c) {
                -1
            } else {
                0
            }
        } else {
            0
        };
        2 * best0 as i32 - offset
    }

    fn remove_doubling(
        &mut self,
        mut max_period: i32,
        mut min_period: i32,
        mut n: i32,
        t0_ref: &mut i32,
        mut prev_period: i32,
        prev_gain: f32,
    ) -> f32 {
        let min_period0 = min_period;
        max_period /= 2;
        min_period /= 2;
        let mut t0 = *t0_ref / 2;
        prev_period /= 2;
        n /= 2;
        let x = max_period as usize;
        if t0 >= max_period {
            t0 = max_period - 1;
        }

        let mut t = t0;
        let buf = &self.pitch_down;
        let mut xx = 0.0f32;
        let mut xy = 0.0f32;
        for i in 0..(n as usize) {
            xx += buf[x + i] * buf[x + i];
            xy += buf[x + i] * buf[(x as i32 + i as i32 - t0) as usize];
        }
        self.yy_lookup[0] = xx;
        let mut yy = xx;
        for i in 1..=(max_period as usize) {
            yy = yy + buf[x - i] * buf[x - i] - buf[x + n as usize - i] * buf[x + n as usize - i];
            self.yy_lookup[i] = yy.max(0.0);
        }
        yy = self.yy_lookup[t0 as usize];
        let mut best_xy = xy;
        let mut best_yy = yy;
        let g0 = pitch_gain(xy, xx, yy);
        let mut g = g0;
        for k in 2..=15 {
            let t1 = (2 * t0 + k) / (2 * k);
            if t1 < min_period {
                break;
            }
            let t1b = if k == 2 {
                if t1 + t0 > max_period { t0 } else { t0 + t1 }
            } else {
                (2 * SECOND_CHECK[k as usize] * t0 + k) / (2 * k)
            };
            let mut xy1 = 0.0f32;
            let mut xy2 = 0.0f32;
            for i in 0..(n as usize) {
                xy1 += buf[x + i] * buf[(x as i32 + i as i32 - t1) as usize];
                xy2 += buf[x + i] * buf[(x as i32 + i as i32 - t1b) as usize];
            }
            xy = 0.5 * (xy1 + xy2);
            yy = 0.5 * (self.yy_lookup[t1 as usize] + self.yy_lookup[t1b as usize]);
            let g1 = pitch_gain(xy, xx, yy);
            let cont = if (t1 - prev_period).abs() <= 1 {
                prev_gain
            } else if (t1 - prev_period).abs() <= 2 && 5 * k * k < t0 {
                0.5 * prev_gain
            } else {
                0.0
            };
            let mut thresh = (0.7 * g0 - cont).max(0.3);
            if t1 < 3 * min_period {
                thresh = (0.85 * g0 - cont).max(0.4);
            } else if t1 < 2 * min_period {
                thresh = (0.9 * g0 - cont).max(0.5);
            }
            if g1 > thresh {
                best_xy = xy;
                best_yy = yy;
                t = t1;
                g = g1;
            }
        }
        best_xy = best_xy.max(0.0);
        let mut pg = if best_yy <= best_xy { 1.0 } else { best_xy / (best_yy + 1.0) };

        let xc0 = inner_prod(buf, x, buf, (x as i32 - (t - 1)) as usize, n as usize);
        let xc1 = inner_prod(buf, x, buf, (x as i32 - t) as usize, n as usize);
        let xc2 = inner_prod(buf, x, buf, (x as i32 - (t + 1)) as usize, n as usize);
        let offset = if (xc2 - xc0) > 0.7 * (xc1 - xc0) {
            1
        } else if (xc0 - xc2) > 0.7 * (xc1 - xc2) {
            -1
        } else {
            0
        };
        if pg > g {
            pg = g;
        }
        *t0_ref = 2 * t + offset;
        if *t0_ref < min_period0 {
            *t0_ref = min_period0;
        }
        pg
    }

    fn compute_rnn(&mut self) {
        let m = RnnoiseModel::get();
        dense(&m.input_dense, &mut self.dense_out, &self.features);
        gru(
            &m.vad_gru,
            &mut self.vad_gru_state,
            &self.dense_out,
            &mut self.gru_z,
            &mut self.gru_r,
            &mut self.gru_h,
        );
        dense(&m.vad_output, &mut self.vad_out, &self.vad_gru_state);
        self.noise_input[0..24].copy_from_slice(&self.dense_out);
        self.noise_input[24..48].copy_from_slice(&self.vad_gru_state);
        self.noise_input[48..90].copy_from_slice(&self.features);
        gru(
            &m.noise_gru,
            &mut self.noise_gru_state,
            &self.noise_input,
            &mut self.gru_z,
            &mut self.gru_r,
            &mut self.gru_h,
        );
        self.denoise_input[0..24].copy_from_slice(&self.vad_gru_state);
        self.denoise_input[24..72].copy_from_slice(&self.noise_gru_state);
        self.denoise_input[72..114].copy_from_slice(&self.features);
        gru(
            &m.denoise_gru,
            &mut self.denoise_gru_state,
            &self.denoise_input,
            &mut self.gru_z,
            &mut self.gru_r,
            &mut self.gru_h,
        );
        dense(&m.denoise_output, &mut self.gains, &self.denoise_gru_state);
    }
}

fn dct(output: &mut [f32], input: &[f32; NB_BANDS]) {
    let table = dct_table();
    let scale = (2.0f64 / 22.0).sqrt();
    for (i, slot) in output.iter_mut().take(NB_BANDS).enumerate() {
        let mut sum = 0.0f32;
        for j in 0..NB_BANDS {
            sum += input[j] * table[j * NB_BANDS + i];
        }
        *slot = (sum as f64 * scale) as f32;
    }
}

fn apply_window(x: &mut [f32; WINDOW_SIZE]) {
    let hw = half_window();
    for i in 0..FRAME_SIZE {
        x[i] *= hw[i];
        x[WINDOW_SIZE - 1 - i] *= hw[i];
    }
}

fn compute_band_energy(band_e: &mut [f32; NB_BANDS], re: &[f32; FREQ_SIZE], im: &[f32; FREQ_SIZE]) {
    let mut sum = [0.0f32; NB_BANDS];
    for i in 0..(NB_BANDS - 1) {
        let band_size = (BAND_EDGES[i + 1] - BAND_EDGES[i]) << 2;
        for j in 0..band_size {
            let frac = j as f32 / band_size as f32;
            let k = (BAND_EDGES[i] << 2) + j;
            let tmp = re[k] * re[k] + im[k] * im[k];
            sum[i] += (1.0 - frac) * tmp;
            sum[i + 1] += frac * tmp;
        }
    }
    sum[0] *= 2.0;
    sum[NB_BANDS - 1] *= 2.0;
    band_e.copy_from_slice(&sum);
}

fn compute_band_corr(
    band_e: &mut [f32; NB_BANDS],
    x_re: &[f32; FREQ_SIZE],
    x_im: &[f32; FREQ_SIZE],
    p_re: &[f32; FREQ_SIZE],
    p_im: &[f32; FREQ_SIZE],
) {
    let mut sum = [0.0f32; NB_BANDS];
    for i in 0..(NB_BANDS - 1) {
        let band_size = (BAND_EDGES[i + 1] - BAND_EDGES[i]) << 2;
        for j in 0..band_size {
            let frac = j as f32 / band_size as f32;
            let k = (BAND_EDGES[i] << 2) + j;
            let tmp = x_re[k] * p_re[k] + x_im[k] * p_im[k];
            sum[i] += (1.0 - frac) * tmp;
            sum[i + 1] += frac * tmp;
        }
    }
    sum[0] *= 2.0;
    sum[NB_BANDS - 1] *= 2.0;
    band_e.copy_from_slice(&sum);
}

fn interp_band_gain(g: &mut [f32; FREQ_SIZE], band_e: &[f32; NB_BANDS]) {
    g.fill(0.0);
    for i in 0..(NB_BANDS - 1) {
        let band_size = (BAND_EDGES[i + 1] - BAND_EDGES[i]) << 2;
        for j in 0..band_size {
            let frac = j as f32 / band_size as f32;
            g[(BAND_EDGES[i] << 2) + j] = (1.0 - frac) * band_e[i] + frac * band_e[i + 1];
        }
    }
}

fn biquad(y: &mut [f32; FRAME_SIZE], mem: &mut [f32; 2], x: &[f32]) {
    for i in 0..FRAME_SIZE {
        let xi = x[i];
        let yi = xi + mem[0];
        mem[0] = (mem[1] as f64 + (-2.0 * xi as f64 - (-1.99599f32 as f64) * yi as f64)) as f32;
        mem[1] = (1.0 * xi as f64 - (0.99600f32 as f64) * yi as f64) as f32;
        y[i] = yi;
    }
}

fn inner_prod(x: &[f32], x_off: usize, y: &[f32], y_off: usize, n: usize) -> f32 {
    let mut xy = 0.0f32;
    for i in 0..n {
        xy += x[x_off + i] * y[y_off + i];
    }
    xy
}

fn find_best_pitch(xcorr: &[f32], y: &[f32], len: usize, max_pitch: usize) -> (usize, usize) {
    let mut syy = 1.0f32;
    let mut best_num0 = -1.0f32;
    let mut best_num1 = -1.0f32;
    let mut best_den0 = 0.0f32;
    let mut best_den1 = 0.0f32;
    let mut best0 = 0usize;
    let mut best1 = 1usize;
    for j in 0..len {
        syy += y[j] * y[j];
    }
    for i in 0..max_pitch {
        if xcorr[i] > 0.0 {
            let xcorr16 = xcorr[i] * 1e-12;
            let num = xcorr16 * xcorr16;
            if num * best_den1 > best_num1 * syy {
                if num * best_den0 > best_num0 * syy {
                    best_num1 = best_num0;
                    best_den1 = best_den0;
                    best1 = best0;
                    best_num0 = num;
                    best_den0 = syy;
                    best0 = i;
                } else {
                    best_num1 = num;
                    best_den1 = syy;
                    best1 = i;
                }
            }
        }
        syy += y[i + len] * y[i + len] - y[i] * y[i];
        syy = syy.max(1.0);
    }
    (best0, best1)
}

fn celt_lpc(lpc: &mut [f32; 4], ac: &[f32; 5], p: usize) {
    let mut error = ac[0];
    lpc.fill(0.0);
    if ac[0] != 0.0 {
        for i in 0..p {
            let mut rr = 0.0f32;
            for j in 0..i {
                rr += lpc[j] * ac[i - j];
            }
            rr += ac[i + 1];
            let r = -rr / error;
            lpc[i] = r;
            for j in 0..((i + 1) >> 1) {
                let tmp1 = lpc[j];
                let tmp2 = lpc[i - 1 - j];
                lpc[j] = tmp1 + r * tmp2;
                lpc[i - 1 - j] = tmp2 + r * tmp1;
            }
            error -= r * r * error;
            if error < 0.001 * ac[0] {
                break;
            }
        }
    }
}

fn pitch_gain(xy: f32, xx: f32, yy: f32) -> f32 {
    (xy as f64 / (1.0 + (xx * yy) as f64).sqrt()) as f32
}

fn tansig_approx(mut x: f32) -> f32 {
    if !(x < 8.0) {
        return 1.0;
    }
    if !(x > -8.0) {
        return -1.0;
    }
    let mut sign = 1.0f32;
    if x < 0.0 {
        x = -x;
        sign = -1.0;
    }
    let i = (((0.5f32 + 25.0 * x) as f64).floor() as usize).min(TANSIG.len() - 1);
    x -= 0.04 * i as f32;
    let mut y = TANSIG[i];
    let dy = 1.0 - y * y;
    y += x * dy * (1.0 - y * x);
    sign * y
}

fn sigmoid_approx(x: f32) -> f32 {
    (0.5 + 0.5 * tansig_approx(0.5 * x) as f64) as f32
}

fn relu(x: f32) -> f32 {
    if x < 0.0 { 0.0 } else { x }
}

fn activate(activation: i32, x: f32) -> f32 {
    if activation == ACTIVATION_SIGMOID {
        sigmoid_approx(x)
    } else if activation == ACTIVATION_TANH {
        tansig_approx(x)
    } else {
        relu(x)
    }
}

fn dense(layer: &DenseLayer, output: &mut [f32], input: &[f32]) {
    let m = layer.inputs;
    let n = layer.neurons;
    for i in 0..n {
        let mut sum = layer.bias[i];
        let row = i * m;
        for j in 0..m {
            sum += layer.weights[row + j] * input[j];
        }
        output[i] = WEIGHTS_SCALE * sum;
    }
    for slot in output.iter_mut().take(n) {
        *slot = activate(layer.activation, *slot);
    }
}

fn gru(
    layer: &GruLayer,
    state: &mut [f32],
    input: &[f32],
    z: &mut [f32],
    r: &mut [f32],
    h: &mut [f32],
) {
    let m = layer.inputs;
    let n = layer.neurons;
    for i in 0..n {
        let mut sum = layer.bias[i];
        let row_in = i * m;
        let row_rec = i * n;
        for j in 0..m {
            sum += layer.input_weights[row_in + j] * input[j];
        }
        for j in 0..n {
            sum += layer.recurrent_weights[row_rec + j] * state[j];
        }
        z[i] = sigmoid_approx(WEIGHTS_SCALE * sum);
    }
    for i in 0..n {
        let mut sum = layer.bias[n + i];
        let row_in = (n + i) * m;
        let row_rec = (n + i) * n;
        for j in 0..m {
            sum += layer.input_weights[row_in + j] * input[j];
        }
        for j in 0..n {
            sum += layer.recurrent_weights[row_rec + j] * state[j];
        }
        r[i] = sigmoid_approx(WEIGHTS_SCALE * sum);
    }
    for i in 0..n {
        let mut sum = layer.bias[2 * n + i];
        let row_in = (2 * n + i) * m;
        let row_rec = (2 * n + i) * n;
        for j in 0..m {
            sum += layer.input_weights[row_in + j] * input[j];
        }
        for j in 0..n {
            sum += layer.recurrent_weights[row_rec + j] * state[j] * r[j];
        }
        let act = activate(layer.activation, WEIGHTS_SCALE * sum);
        h[i] = z[i] * state[i] + (1.0 - z[i]) * act;
    }
    state[..n].copy_from_slice(&h[..n]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_loads_with_expected_dimensions() {
        assert_eq!(MODEL_BYTES.len(), EXPECTED_MODEL_BYTES);
        let m = RnnoiseModel::get();
        assert_eq!(m.input_dense.inputs, 42);
        assert_eq!(m.input_dense.neurons, 24);
        assert_eq!(m.vad_gru.neurons, 24);
        assert_eq!(m.noise_gru.neurons, 48);
        assert_eq!(m.denoise_gru.neurons, 96);
        assert_eq!(m.denoise_output.neurons, 22);
        assert_eq!(m.vad_output.neurons, 1);
    }

    #[test]
    fn process_silence_returns_zero_vad_and_finite_output() {
        let mut rn = Rnnoise::new();
        let mut frame = [0.0f32; FRAME_SIZE];
        let vad = rn.process_frame(&mut frame);
        assert_eq!(vad, 0.0);
        assert!(frame.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn process_tone_frames_returns_valid_vad_and_finite_audio() {
        let mut rn = Rnnoise::new();
        let mut frame = [0.0f32; FRAME_SIZE];
        for blk in 0..10 {
            for i in 0..FRAME_SIZE {
                let t = (blk * FRAME_SIZE + i) as f32 / 48_000.0;
                frame[i] = 8000.0 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            }
            let vad = rn.process_frame(&mut frame);
            assert!(vad.is_finite() && (0.0..=1.0).contains(&vad), "vad out of range: {vad}");
            assert!(frame.iter().all(|s| s.is_finite()), "non-finite output sample");
        }
    }

    #[test]
    fn fft_forward_and_inverse_roundtrip() {
        let mut rn = Rnnoise::new();
        let mut input = [0.0f32; WINDOW_SIZE];
        for (i, slot) in input.iter_mut().enumerate() {
            *slot = (2.0 * std::f32::consts::PI * 7.0 * i as f32 / WINDOW_SIZE as f32).sin();
        }
        let mut re = [0.0f32; FREQ_SIZE];
        let mut im = [0.0f32; FREQ_SIZE];
        rn.forward_transform(&input, &mut re, &mut im);
        rn.x_re = re;
        rn.x_im = im;
        rn.inverse_transform();
        for i in 0..WINDOW_SIZE {
            assert!((rn.windowed[i] - input[i]).abs() < 1e-4, "mismatch at {i}");
        }
    }
}
