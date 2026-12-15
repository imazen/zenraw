//! Standard TIFF 6.0, TIFF/EP (ISO 12234-2), EXIF, DNG 1.0–1.7.1, and Apple tag IDs.
//!
//! All tag numbers come directly from public specifications.

// ── Baseline TIFF 6.0 & TIFF/EP ──────────────────────────────────────
pub const NEW_SUBFILE_TYPE: u16 = 0x00FE; // 254
pub const SUBFILE_TYPE: u16 = 0x00FF; // 255
pub const IMAGE_WIDTH: u16 = 0x0100; // 256
pub const IMAGE_LENGTH: u16 = 0x0101; // 257
pub const BITS_PER_SAMPLE: u16 = 0x0102; // 258
pub const COMPRESSION: u16 = 0x0103; // 259
pub const PHOTOMETRIC_INTERPRETATION: u16 = 0x0106; // 262
pub const MAKE: u16 = 0x010F; // 271
pub const MODEL: u16 = 0x0110; // 272
pub const STRIP_OFFSETS: u16 = 0x0111; // 273
pub const ORIENTATION: u16 = 0x0112; // 274
pub const SAMPLES_PER_PIXEL: u16 = 0x0115; // 277
pub const ROWS_PER_STRIP: u16 = 0x0116; // 278
pub const STRIP_BYTE_COUNTS: u16 = 0x0117; // 279
pub const PLANAR_CONFIGURATION: u16 = 0x011C; // 284
pub const PREDICTOR: u16 = 0x013D; // 317
pub const TILE_WIDTH: u16 = 0x0142; // 322
pub const TILE_LENGTH: u16 = 0x0143; // 323
pub const TILE_OFFSETS: u16 = 0x0144; // 324
pub const TILE_BYTE_COUNTS: u16 = 0x0145; // 325
pub const SUB_IFDS: u16 = 0x014A; // 330
pub const SAMPLE_FORMAT: u16 = 0x0153; // 339
pub const JPEG_INTERCHANGE_FORMAT: u16 = 0x0201; // 513
pub const JPEG_INTERCHANGE_FORMAT_LENGTH: u16 = 0x0202; // 514
pub const YCBCR_COEFFICIENTS: u16 = 0x0211; // 529
pub const YCBCR_SUB_SAMPLING: u16 = 0x0212; // 530
pub const YCBCR_POSITIONING: u16 = 0x0213; // 531
pub const REFERENCE_BLACK_WHITE: u16 = 0x0214; // 532
pub const XMP: u16 = 0x02BC; // 700
pub const CFA_REPEAT_PATTERN_DIM: u16 = 0x828D; // 33421
pub const CFA_PATTERN: u16 = 0x828E; // 33422
pub const EXIF_IFD: u16 = 0x8769; // 34665
pub const ICC_PROFILE: u16 = 0x8773; // 34675
pub const GPS_IFD: u16 = 0x8825; // 34853
pub const MAKER_NOTE: u16 = 0x927C; // 37500

// ── DNG 1.0–1.7.1 Specification Tags ─────────────────────────────────
pub const DNG_VERSION: u16 = 0xC612; // 50706
pub const DNG_BACKWARD_VERSION: u16 = 0xC613; // 50707
pub const UNIQUE_CAMERA_MODEL: u16 = 0xC614; // 50708
pub const LOCALIZED_CAMERA_MODEL: u16 = 0xC615; // 50709
pub const CFA_PLANE_COLOR: u16 = 0xC616; // 50710
pub const CFA_LAYOUT: u16 = 0xC617; // 50711
pub const LINEARIZATION_TABLE: u16 = 0xC618; // 50712
pub const BLACK_LEVEL_REPEAT_DIM: u16 = 0xC619; // 50713
pub const BLACK_LEVEL: u16 = 0xC61A; // 50714
pub const BLACK_LEVEL_DELTA_H: u16 = 0xC61B; // 50715
pub const BLACK_LEVEL_DELTA_V: u16 = 0xC61C; // 50716
pub const WHITE_LEVEL: u16 = 0xC61D; // 50717
pub const DEFAULT_SCALE: u16 = 0xC61E; // 50718
pub const DEFAULT_CROP_ORIGIN: u16 = 0xC61F; // 50719
pub const DEFAULT_CROP_SIZE: u16 = 0xC620; // 50720
pub const COLOR_MATRIX_1: u16 = 0xC621; // 50721
pub const COLOR_MATRIX_2: u16 = 0xC622; // 50722
pub const CAMERA_CALIBRATION_1: u16 = 0xC623; // 50723
pub const CAMERA_CALIBRATION_2: u16 = 0xC624; // 50724
pub const REDUCTION_MATRIX_1: u16 = 0xC625; // 50725
pub const REDUCTION_MATRIX_2: u16 = 0xC626; // 50726
pub const ANALOG_BALANCE: u16 = 0xC627; // 50727
pub const AS_SHOT_NEUTRAL: u16 = 0xC628; // 50728
pub const AS_SHOT_WHITE_XY: u16 = 0xC629; // 50729
pub const BASELINE_EXPOSURE: u16 = 0xC62A; // 50730
pub const BASELINE_NOISE: u16 = 0xC62B; // 50731
pub const BASELINE_SHARPNESS: u16 = 0xC62C; // 50732
pub const BAYER_GREEN_SPLIT: u16 = 0xC62D; // 50733
pub const LINEAR_RESPONSE_LIMIT: u16 = 0xC62E; // 50734
pub const ANTI_ALIAS_STRENGTH: u16 = 0xC632; // 50738
pub const DNG_PRIVATE_DATA: u16 = 0xC634; // 50740
pub const CALIBRATION_ILLUMINANT_1: u16 = 0xC65A; // 50778
pub const CALIBRATION_ILLUMINANT_2: u16 = 0xC65B; // 50779
pub const BEST_QUALITY_SCALE: u16 = 0xC65C; // 50780
pub const ACTIVE_AREA: u16 = 0xC68D; // 50829
pub const MASKED_AREAS: u16 = 0xC68E; // 50830
pub const PROFILE_CALIBRATION_SIGNATURE: u16 = 0xC6F4; // 50932
pub const PROFILE_HUE_SAT_MAP_DIMS: u16 = 0xC6F9; // 50937
pub const PROFILE_HUE_SAT_MAP_DATA_1: u16 = 0xC6FA; // 50938
pub const PROFILE_HUE_SAT_MAP_DATA_2: u16 = 0xC6FB; // 50939
pub const PROFILE_HUE_SAT_MAP_ENCODING: u16 = 0xC7A3; // 51107
pub const PROFILE_NAME: u16 = 0xC6F8; // 50936
pub const PROFILE_TONE_CURVE: u16 = 0xC6FC; // 50940
pub const PROFILE_EMBED_POLICY: u16 = 0xC6FD; // 50941
pub const FORWARD_MATRIX_1: u16 = 0xC714; // 50964
pub const FORWARD_MATRIX_2: u16 = 0xC715; // 50965
pub const PROFILE_LOOK_TABLE_DIMS: u16 = 0xC725; // 50981
pub const PROFILE_LOOK_TABLE_DATA: u16 = 0xC726; // 50982
pub const OPCODE_LIST_1: u16 = 0xC740; // 51008
pub const OPCODE_LIST_2: u16 = 0xC741; // 51009
pub const OPCODE_LIST_3: u16 = 0xC74E; // 51022
pub const NOISE_PROFILE: u16 = 0xC761; // 51041
pub const DEFAULT_USER_CROP: u16 = 0xC7B5; // 51125
pub const BASELINE_EXPOSURE_OFFSET: u16 = 0xC7A5; // 51109
pub const PROFILE_GAIN_TABLE_MAP: u16 = 0xCD2D; // 52525 (DNG 1.6)
pub const SEMANTIC_NAME: u16 = 0xCD2E; // 52526 (DNG 1.6 / Apple AuxType)
pub const CALIBRATION_ILLUMINANT_3: u16 = 0xCD31; // 52529 (DNG 1.6)
pub const CAMERA_CALIBRATION_3: u16 = 0xCD32; // 52530
pub const COLOR_MATRIX_3: u16 = 0xCD33; // 52531
pub const FORWARD_MATRIX_3: u16 = 0xCD34; // 52532
pub const ILLUMINANT_DATA_1: u16 = 0xCD35; // 52533
pub const ILLUMINANT_DATA_2: u16 = 0xCD36; // 52534
pub const ILLUMINANT_DATA_3: u16 = 0xCD37; // 52535
pub const PROFILE_HUE_SAT_MAP_DATA_3: u16 = 0xCD39; // 52537
pub const REDUCTION_MATRIX_3: u16 = 0xCD3A; // 52538
pub const PROFILE_GAIN_TABLE_MAP_2: u16 = 0xCD40; // 52544 (DNG 1.7)

// ── Compression values ───────────────────────────────────────────────
pub const COMPRESSION_UNCOMPRESSED: u16 = 1;
pub const COMPRESSION_OLD_JPEG: u16 = 6; // CR2 / old-style JPEG (SOF3 LJPEG in CR2 IFD3)
pub const COMPRESSION_JPEG: u16 = 7; // Lossless JPEG (SOF3) or baseline JPEG
pub const COMPRESSION_DEFLATE: u16 = 8; // Adobe Deflate (zlib)
pub const COMPRESSION_LEAF_KODAK_JPEG: u16 = 99; // Leaf .mos / Kodak LJPEG-92
pub const COMPRESSION_SONY_ARW2: u16 = 32767; // Sony ARW 2.x 16-pixel block delta
pub const COMPRESSION_PACKBITS: u16 = 32773; // Used by older Pentax PEF for 12-bit packed MSB
pub const COMPRESSION_OLD_DEFLATE: u16 = 32946;
pub const COMPRESSION_NIKON_NEF: u16 = 34713; // Nikon lossless/lossy Huffman NEF
pub const COMPRESSION_NIKON_HE: u16 = 34718; // Nikon High Efficiency (opt-in `nikon-he` feature)
pub const COMPRESSION_LOSSY_JPEG: u16 = 34892; // DNG lossy JPEG (8-bit YCbCr/RGB)
pub const COMPRESSION_FUJI_IS: u16 = 0x4953; // Fujifilm RAF "IS" lossless Golomb-Rice compression
pub const COMPRESSION_JXL: u16 = 52546; // DNG 1.7 JPEG XL
pub const COMPRESSION_PENTAX_HUFFMAN: u16 = 65535; // Pentax lossless Huffman PEF

// ── Vendor TIFF & MakerNote Tags (publicly documented) ───────────────
pub const LEAF_MOS_METADATA: u16 = 0x8606; // Leaf PKTS key-value metadata
pub const CR2_RAW_IFD_FLAG: u16 = 0xC5D8;
pub const CR2_SRAW_TYPE: u16 = 0xC5E0;
pub const CR2_SLICE: u16 = 0xC640; // [slice_count, slice_width, last_slice_width]

// Canon MakerNote tags (public ExifTool/TIFF tags)
pub const CANON_MK_CAMERA_SETTINGS: u16 = 0x0001;
pub const CANON_MK_SHOT_INFO: u16 = 0x0004;
pub const CANON_MK_ASPECT_INFO: u16 = 0x009A;
pub const CANON_MK_SENSOR_INFO: u16 = 0x00E0;
pub const CANON_MK_COLOR_DATA: u16 = 0x4001;

// Pentax MakerNote tags (public ExifTool/TIFF tags)
pub const PENTAX_MK_RAW_BORDER: u16 = 0x0038;
pub const PENTAX_MK_RAW_SIZE: u16 = 0x0039;
pub const PENTAX_MK_BLACK_POINT: u16 = 0x0200;
pub const PENTAX_MK_WHITE_POINT: u16 = 0x0201;
pub const PENTAX_MK_HUFFMAN_TABLE: u16 = 0x0220;
pub const PENTAX_MK_WHITE_LEVEL: u16 = 0x0224;

// Nikon MakerNote tags (public ExifTool/TIFF tags)
pub const NIKON_MK_WB_RB_LEVELS: u16 = 0x000C;
pub const NIKON_MK_BLACK_LEVEL: u16 = 0x003D;
pub const NIKON_MK_CROP_HI_SPEED: u16 = 0x0045;
pub const NIKON_MK_COMPRESSION_INFO: u16 = 0x0051;
pub const NIKON_MK_NEF_CURVE_1: u16 = 0x008C;
pub const NIKON_MK_NEF_COMPRESSION: u16 = 0x0093;
pub const NIKON_MK_LINEARIZATION_TABLE: u16 = 0x0096;
pub const NIKON_MK_COLOR_BALANCE: u16 = 0x0097;

// Sony ARW SubIFD & SR2SubIFD tags (public ExifTool/TIFF tags)
pub const SONY_RAW_FILE_TYPE: u16 = 0x7000;
pub const SONY_TONE_CURVE: u16 = 0x7010;
pub const SONY_RAW_IMAGE_SIZE: u16 = 0x7038;
pub const SONY_SR2_SUB_IFD_OFFSET: u16 = 0x7200;
pub const SONY_SR2_SUB_IFD_LENGTH: u16 = 0x7201;
pub const SONY_SR2_SUB_IFD_KEY: u16 = 0x7221;
pub const SONY_BLACK_LEVEL: u16 = 0x7310;
pub const SONY_WB_RGGB_LEVELS: u16 = 0x7313;
pub const SONY_COLOR_MATRIX: u16 = 0x7800;
pub const SONY_WHITE_LEVEL: u16 = 0x787F;

// Fujifilm RAF embedded CFA TIFF (`FujiIFD`) tags (public ExifTool/TIFF tags)
pub const FUJI_RAW_IFD: u16 = 0xF000;
pub const FUJI_RAW_IMAGE_FULL_WIDTH: u16 = 0xF001;
pub const FUJI_RAW_IMAGE_FULL_HEIGHT: u16 = 0xF002;
pub const FUJI_BITS_PER_SAMPLE: u16 = 0xF003;
pub const FUJI_STRIP_OFFSETS: u16 = 0xF007;
pub const FUJI_STRIP_BYTE_COUNTS: u16 = 0xF008;
pub const FUJI_BLACK_LEVEL: u16 = 0xF00A;
pub const FUJI_WB_GRB_LEVELS_STANDARD: u16 = 0xF00C;
pub const FUJI_WB_GRB_LEVELS_AUTO: u16 = 0xF00D;
pub const FUJI_WB_GRB_LEVELS: u16 = 0xF00E;

// Panasonic / Leica RW2 / RWL IFD0 tags (public ExifTool/TIFF tags)
pub const PANASONIC_RAW_VERSION: u16 = 0x0001;
pub const PANASONIC_SENSOR_WIDTH: u16 = 0x0002;
pub const PANASONIC_SENSOR_HEIGHT: u16 = 0x0003;
pub const PANASONIC_SENSOR_TOP_BORDER: u16 = 0x0004;
pub const PANASONIC_SENSOR_LEFT_BORDER: u16 = 0x0005;
pub const PANASONIC_SENSOR_BOTTOM_BORDER: u16 = 0x0006;
pub const PANASONIC_SENSOR_RIGHT_BORDER: u16 = 0x0007;
pub const PANASONIC_CFA_PATTERN: u16 = 0x0009;
pub const PANASONIC_BITS_PER_SAMPLE: u16 = 0x000A;
pub const PANASONIC_LINEARITY_LIMIT_RED: u16 = 0x000E;
pub const PANASONIC_LINEARITY_LIMIT_GREEN: u16 = 0x000F;
pub const PANASONIC_LINEARITY_LIMIT_BLUE: u16 = 0x0010;
pub const PANASONIC_RED_BALANCE: u16 = 0x0011;
pub const PANASONIC_BLUE_BALANCE: u16 = 0x0012;
pub const PANASONIC_BLACK_LEVEL_RED: u16 = 0x001C;
pub const PANASONIC_BLACK_LEVEL_GREEN: u16 = 0x001D;
pub const PANASONIC_BLACK_LEVEL_BLUE: u16 = 0x001E;
pub const PANASONIC_WB_RED_LEVEL: u16 = 0x0024;
pub const PANASONIC_WB_GREEN_LEVEL: u16 = 0x0025;
pub const PANASONIC_WB_BLUE_LEVEL: u16 = 0x0026;
pub const PANASONIC_RAW_FORMAT: u16 = 0x002D;
pub const PANASONIC_JPG_FROM_RAW: u16 = 0x002E;
pub const PANASONIC_RAW_DATA_OFFSET: u16 = 0x0118;

// Olympus / OM System ORF MakerNote & ImageProcessing SubIFD tags (public ExifTool/TIFF tags)
pub const OLYMPUS_MK_COLOR_MATRIX_OLD: u16 = 0x1011;
pub const OLYMPUS_MK_BLACK_LEVEL_OLD: u16 = 0x1012;
pub const OLYMPUS_MK_RED_BALANCE_OLD: u16 = 0x1017;
pub const OLYMPUS_MK_BLUE_BALANCE_OLD: u16 = 0x1018;
pub const OLYMPUS_MK_VALID_BITS_OLD: u16 = 0x102C;
pub const OLYMPUS_MK_IMAGE_WIDTH_OLD: u16 = 0x102E;
pub const OLYMPUS_MK_IMAGE_HEIGHT_OLD: u16 = 0x102F;
pub const OLYMPUS_MK_EQUIPMENT_IFD: u16 = 0x2010;
pub const OLYMPUS_MK_CAMERA_SETTINGS_IFD: u16 = 0x2020;
pub const OLYMPUS_MK_RAW_DEVELOPMENT_IFD: u16 = 0x2030;
pub const OLYMPUS_MK_IMAGE_PROCESSING_IFD: u16 = 0x2040;

// Olympus ImageProcessing (0x2040) SubIFD tags
pub const OLYMPUS_IP_WB_RB_LEVELS: u16 = 0x0100;
pub const OLYMPUS_IP_COLOR_MATRIX: u16 = 0x0200;
pub const OLYMPUS_IP_BLACK_LEVEL_2: u16 = 0x0600;
pub const OLYMPUS_IP_VALID_BITS: u16 = 0x0611;
pub const OLYMPUS_IP_CROP_LEFT: u16 = 0x0612;
pub const OLYMPUS_IP_CROP_TOP: u16 = 0x0613;
pub const OLYMPUS_IP_CROP_WIDTH: u16 = 0x0614;
pub const OLYMPUS_IP_CROP_HEIGHT: u16 = 0x0615;
pub const OLYMPUS_IP_SENSOR_CALIBRATION: u16 = 0x0805;

// ── PhotometricInterpretation values ─────────────────────────────────
pub const PHOTOMETRIC_BLACK_IS_ZERO: u16 = 1;
pub const PHOTOMETRIC_RGB: u16 = 2;
pub const PHOTOMETRIC_YCBCR: u16 = 6;
pub const PHOTOMETRIC_CFA: u16 = 32803; // 0x8023
pub const PHOTOMETRIC_LINEAR_RAW: u16 = 34892; // 0x884C
pub const PHOTOMETRIC_DEPTH: u16 = 51177;
pub const PHOTOMETRIC_SEMANTIC_MASK: u16 = 52527; // 0xCD2F

// ── SampleFormat values ──────────────────────────────────────────────
pub const SAMPLE_FORMAT_UINT: u16 = 1;
pub const SAMPLE_FORMAT_INT: u16 = 2;
pub const SAMPLE_FORMAT_FLOAT: u16 = 3;

// ── Predictor values ─────────────────────────────────────────────────
pub const PREDICTOR_NONE: u16 = 1;
pub const PREDICTOR_HORIZONTAL_DIFF: u16 = 2;
pub const PREDICTOR_FLOATING_POINT: u16 = 3;
pub const PREDICTOR_FLOATING_POINT_2X: u16 = 34894;
pub const PREDICTOR_FLOATING_POINT_4X: u16 = 34895;
