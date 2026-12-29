//! The I2S side of the audio path (feature `hal`): one full-duplex bus with a streaming DMA
//! ring in each direction. See `docs/AUDIO.md`, "I2S on the ESP32-S3".

use esp_hal::{
    Blocking,
    dma::{DmaRxStreamBuf, DmaTxStreamBuf},
    i2s::master::{
        Channels, DataFormat, I2s, I2sRx, I2sRxDmaTransfer, I2sTx, I2sTxDmaTransfer, TdmConfig,
    },
    peripherals::{DMA_CH0, GPIO14, GPIO15, GPIO16, GPIO38, GPIO45, I2S0},
    time::Rate,
};

use crate::audio::{FRAME_BYTES, SAMPLE_RATE};

pub type RxTransfer = I2sRxDmaTransfer<'static, Blocking, DmaRxStreamBuf>;
pub type TxTransfer = I2sTxDmaTransfer<'static, Blocking, DmaTxStreamBuf>;

/// The peripherals and pins of the audio bus.
pub struct I2sParts {
    pub i2s: I2S0<'static>,
    pub dma: DMA_CH0<'static>,
    pub mclk: GPIO14<'static>,
    pub bclk: GPIO15<'static>,
    pub ws: GPIO38<'static>,
    pub dout: GPIO45<'static>,
    pub din: GPIO16<'static>,
}

/// Set the bus up at [`SAMPLE_RATE`], 16-bit stereo, MCLK = 256 × fs. TX owns BCLK and WS;
/// RX shares them internally (signal loopback).
pub fn i2s_bus(p: I2sParts) -> (I2sRx<'static, Blocking>, I2sTx<'static, Blocking>) {
    let i2s = I2s::new(
        p.i2s,
        p.dma,
        TdmConfig::new_tdm_philips()
            .with_signal_loopback(true)
            .with_sample_rate(Rate::from_hz(SAMPLE_RATE))
            .with_data_format(DataFormat::Data16Channel16)
            .with_channels(Channels::STEREO),
    )
    .expect("I2S config")
    .with_mclk(p.mclk);
    let tx = i2s
        .i2s_tx
        .with_bclk(p.bclk)
        .with_ws(p.ws)
        .with_dout(p.dout)
        .build();
    let rx = i2s.i2s_rx.with_din(p.din).build();
    (rx, tx)
}

/// The two streaming DMA transfers. Kept together so a stall can restart both.
pub struct Streams {
    rx: Option<RxTransfer>,
    tx: Option<TxTransfer>,
    /// Bytes of an RX frame split across two pops. esp-hal starts RX with an EOF count
    /// that is not a whole number of frames, so a DMA descriptor can end mid-frame.
    /// Dropping the remainder shifted the stream by one sample, which swapped the two
    /// slots every 1024 frames (measured: playback of one slot had 60 ms gaps).
    rx_partial: [u8; FRAME_BYTES],
    rx_partial_len: usize,
}

impl Streams {
    pub fn start(
        rx: I2sRx<'static, Blocking>,
        tx: I2sTx<'static, Blocking>,
        rx_buf: DmaRxStreamBuf,
        tx_buf: DmaTxStreamBuf,
    ) -> Self {
        // RX first: it is a slave of TX's clocks (signal loopback) and waits for them.
        let rx = rx.read(rx_buf).map_err(|(e, ..)| e).expect("I2S RX start");
        // The TX ring starts full of zeros (silence).
        let tx = tx.write(tx_buf).map_err(|(e, ..)| e).expect("I2S TX start");
        Self {
            rx: Some(rx),
            tx: Some(tx),
            rx_partial: [0; FRAME_BYTES],
            rx_partial_len: 0,
        }
    }

    /// Pop what RX has into `scratch` and hand each whole frame to `frame`, keeping a
    /// frame split across pops for the next call. Returns the bytes popped.
    pub fn pop_frames(
        &mut self,
        scratch: &mut [u8],
        mut frame: impl FnMut([u8; FRAME_BYTES]),
    ) -> usize {
        let n = self.rx.as_mut().expect("rx running").pop(scratch);
        for &b in &scratch[..n] {
            self.rx_partial[self.rx_partial_len] = b;
            self.rx_partial_len += 1;
            if self.rx_partial_len == FRAME_BYTES {
                self.rx_partial_len = 0;
                frame(self.rx_partial);
            }
        }
        n
    }

    pub fn tx(&mut self) -> &mut TxTransfer {
        self.tx.as_mut().expect("tx running")
    }

    pub fn stop(
        &mut self,
    ) -> (
        I2sRx<'static, Blocking>,
        I2sTx<'static, Blocking>,
        DmaRxStreamBuf,
        DmaTxStreamBuf,
    ) {
        let (tx, tx_buf) = self.tx.take().expect("tx running").stop();
        let (rx, rx_buf) = self.rx.take().expect("rx running").stop();
        (rx, tx, rx_buf, tx_buf)
    }

    pub fn restart(&mut self) {
        let (rx, tx, rx_buf, tx_buf) = self.stop();
        *self = Self::start(rx, tx, rx_buf, tx_buf);
    }
}
