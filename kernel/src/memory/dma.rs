use wost::mm::DmaSegment;
use wost::mm::pool::{Earmark, FrameKind};
use wost::mm::slab::{Blank, ObjectPage};

use crate::processors::MAX_PROCESSORS;

const BLOCK_CAPACITY: usize = 2 * virtio::net::PAGES;
pub(crate) const BLOCKS: usize = MAX_PROCESSORS.div_ceil(2);
const _: () = assert!(
    e1000e::PAGES <= BLOCK_CAPACITY
        && nvme::READ_BATCH <= BLOCK_CAPACITY
        && virtio::block::queue::PAGES <= virtio::net::PAGES,
    "driver descriptors exceed their charged blocks"
);

struct Block([DmaSegment; BLOCK_CAPACITY]);

impl Blank for Block {
    const BLANK: Self = Self([const { DmaSegment::VACANT }; BLOCK_CAPACITY]);
}

struct Blocks {
    data: [Option<ObjectPage<Block, 1>>; BLOCKS],
    control: Option<[DmaSegment; 2]>,
}

impl Blank for Blocks {
    const BLANK: Self = Self {
        data: [const { None }; BLOCKS],
        control: None,
    };
}

#[derive(Debug)]
pub(crate) struct Segments {
    home: ObjectPage<Blocks, 1>,
    len: usize,
}

impl Segments {
    pub(super) fn frames_for(len: u32) -> Option<u32> {
        let blocks = (len as usize).div_ceil(BLOCK_CAPACITY);
        (blocks <= BLOCKS).then_some(1 + blocks as u32)
    }

    pub(super) fn new(earmark: &mut Earmark, len: usize) -> Self {
        let home = blank_page(earmark);
        let mut segments = Self { home, len };
        for block in &mut segments.home_mut().data[..len.div_ceil(BLOCK_CAPACITY)] {
            *block = Some(blank_page(earmark));
        }
        segments
    }

    fn home_mut(&mut self) -> &mut Blocks {
        self.home
            .get_mut(0, 0)
            .unwrap_or_else(|| panic!("a DMA descriptor directory lost its page"))
    }

    pub(super) fn init(&mut self, index: usize, segment: DmaSegment) {
        assert!(index < self.len, "a descriptor ran past its DMA loan");
        let block = self.home_mut().data[index / BLOCK_CAPACITY]
            .as_mut()
            .unwrap_or_else(|| panic!("a DMA descriptor block is missing"));
        let block = block
            .get_mut(0, 0)
            .unwrap_or_else(|| panic!("a DMA block lost its descriptors"));
        block.0[index % BLOCK_CAPACITY] = segment;
    }

    pub(super) fn init_control(&mut self, control: [DmaSegment; 2]) {
        self.home_mut().control = Some(control);
    }

    pub(crate) fn pair(&mut self, index: usize) -> Option<&mut [DmaSegment; 2]> {
        let at = index.checked_mul(2)?;
        if at >= self.len || self.len - at < 2 {
            return None;
        }
        let block = self.home_mut().data[at / BLOCK_CAPACITY].as_mut()?;
        let offset = at % BLOCK_CAPACITY;
        block
            .get_mut(0, 0)?
            .0
            .get_mut(offset..offset + 2)?
            .try_into()
            .ok()
    }

    pub(crate) fn contiguous(&mut self) -> &mut [DmaSegment] {
        let len = self.len;
        self.home_mut().data[0]
            .as_mut()
            .and_then(|page| page.get_mut(0, 0))
            .and_then(|block| block.0.get_mut(..len))
            .unwrap_or(&mut [])
    }

    pub(crate) fn slices(&mut self) -> ([&mut [DmaSegment]; BLOCKS], Option<&mut [DmaSegment; 2]>) {
        let mut remaining = self.len;
        let Blocks { data, control } = self.home_mut();
        let mut slices: [&mut [DmaSegment]; BLOCKS] =
            core::array::from_fn(|_| -> &mut [DmaSegment] { &mut [] });
        for (page, slice) in data.iter_mut().zip(&mut slices) {
            if let Some(page) = page {
                let count = remaining.min(BLOCK_CAPACITY);
                let block = page
                    .get_mut(0, 0)
                    .unwrap_or_else(|| panic!("a DMA block lost its descriptors"));
                *slice = &mut block.0[..count];
                remaining -= count;
            }
        }
        (slices, control.as_mut())
    }

    pub(super) fn reusable(&mut self) -> bool {
        let (slices, control) = self.slices();
        slices
            .into_iter()
            .flatten()
            .chain(control.into_iter().flatten())
            .all(|page| !page.has_mapping() && !page.is_retained())
    }
}

impl Drop for Segments {
    fn drop(&mut self) {
        for page in self.home_mut().data.iter_mut().flatten() {
            end_page(page);
        }
        end_page(&mut self.home);
    }
}

fn blank_page<T: Blank>(earmark: &mut Earmark) -> ObjectPage<T, 1> {
    let frame = earmark
        .take(FrameKind::ArenaObject)
        .unwrap_or_else(|| panic!("a DMA descriptor page outran its earmark"));
    let mut page = ObjectPage::open(frame, 0);
    assert!(page.insert_blank().is_some(), "a fresh DMA page was full");
    page
}

fn end_page<T>(page: &mut ObjectPage<T, 1>) {
    assert!(page.release(0, 0).is_ok(), "a DMA page lost its owner");
    assert!(
        page.drop_in_place(0, 0).is_ok(),
        "a DMA page was still held"
    );
}
