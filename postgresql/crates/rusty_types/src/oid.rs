//! PostgreSQL type OID constants.
//!
//! The numeric values match PostgreSQL's `pg_type.oid` assignments so that
//! wire-protocol messages and catalog rows can be produced without a lookup
//! table. Only the types needed by the current type system are listed.

/// Invalid OID (`InvalidOid`), used when a value has no assigned type OID.
pub const OID_INVALID: u32 = 0;

/// `bool` (`boolean`).
pub const OID_BOOL: u32 = 16;

/// `bytea`.
pub const OID_BYTEA: u32 = 17;

/// `char` (`"char"`, a single byte).
pub const OID_CHAR: u32 = 18;

/// `name`.
pub const OID_NAME: u32 = 19;

/// `int8` (`bigint`).
pub const OID_INT8: u32 = 20;

/// `int2` (`smallint`).
pub const OID_INT2: u32 = 21;

/// `int4` (`integer`).
pub const OID_INT4: u32 = 23;

/// `text`.
pub const OID_TEXT: u32 = 25;

/// `bpchar` (`character`).
pub const OID_BPCHAR: u32 = 1042;

/// `varchar` (`character varying`).
pub const OID_VARCHAR: u32 = 1043;

/// `oid`.
pub const OID_OID: u32 = 26;

/// `tid`.
pub const OID_TID: u32 = 27;

/// `xid`.
pub const OID_XID: u32 = 28;

/// `cid`.
pub const OID_CID: u32 = 29;

/// `oidvector`.
pub const OID_OIDVECTOR: u32 = 30;

/// `int2vector`.
pub const OID_INT2VECTOR: u32 = 22;

/// `regproc`.
pub const OID_REGPROC: u32 = 24;

/// `regclass`.
pub const OID_REGCLASS: u32 = 2205;

/// `void`.
pub const OID_VOID: u32 = 2278;

/// `trigger`.
pub const OID_TRIGGER: u32 = 2279;

/// `event_trigger`.
pub const OID_EVENT_TRIGGER: u32 = 3838;

/// `cstring`.
pub const OID_CSTRING: u32 = 2275;

/// `internal`.
pub const OID_INTERNAL: u32 = 2281;

/// `language_handler`.
pub const OID_LANGUAGE_HANDLER: u32 = 2280;

/// `fdw_handler`.
pub const OID_FDW_HANDLER: u32 = 3115;

/// `index_am_handler`.
pub const OID_INDEX_AM_HANDLER: u32 = 325;

/// `tsm_handler`.
pub const OID_TSM_HANDLER: u32 = 3310;

/// `table_am_handler`.
pub const OID_TABLE_AM_HANDLER: u32 = 269;

/// `pg_ddl_command`.
pub const OID_PG_DDL_COMMAND: u32 = 32;

/// `pg_node_tree`.
pub const OID_PG_NODE_TREE: u32 = 194;

/// `unknown`.
pub const OID_UNKNOWN: u32 = 705;

/// `pg_ndistinct`.
pub const OID_PG_NDISTINCT: u32 = 3361;

/// `pg_dependencies`.
pub const OID_PG_DEPENDENCIES: u32 = 3402;

/// `pg_mcv_list`.
pub const OID_PG_MCV_LIST: u32 = 5017;

/// `pg_snapshot`.
pub const OID_PG_SNAPSHOT: u32 = 5038;

/// `txid_snapshot`.
pub const OID_TXID_SNAPSHOT: u32 = 2970;

/// `regtype`.
pub const OID_REGTYPE: u32 = 2206;

/// `regprocedure`.
pub const OID_REGPROCEDURE: u32 = 2202;

/// `regoper`.
pub const OID_REGOPER: u32 = 2203;

/// `regoperator`.
pub const OID_REGOPERATOR: u32 = 2204;

/// `regconfig`.
pub const OID_REGCONFIG: u32 = 3734;

/// `regdictionary`.
pub const OID_REGDICTIONARY: u32 = 3769;

/// `regcollation`.
pub const OID_REGCOLLATION: u32 = 4191;

/// `regclass[]`, the array type returned by `pg_partition_ancestors`.
pub const OID_REGCLASS_ARRAY: u32 = 2210;

/// `pg_lsn`.
pub const OID_PG_LSN: u32 = 3220;

/// `regnamespace`.
pub const OID_REGNAMESPACE: u32 = 4089;

/// `regrole`.
pub const OID_REGROLE: u32 = 4096;

/// `xid8`.
pub const OID_XID8: u32 = 5069;

/// `json`.
pub const OID_JSON: u32 = 114;

/// `xml`.
pub const OID_XML: u32 = 142;

/// `money`.
pub const OID_MONEY: u32 = 790;

/// `tsvector`.
pub const OID_TSVECTOR: u32 = 3614;

/// `tsquery`.
pub const OID_TSQUERY: u32 = 3615;

/// `record`, the pseudo-type of anonymous composite values.
pub const OID_RECORD: u32 = 2249;

/// `aclitem`.
pub const OID_ACLITEM: u32 = 1033;

/// `jsonpath`.
pub const OID_JSONPATH: u32 = 4072;

/// `float4` (`real`).
pub const OID_FLOAT4: u32 = 700;

/// `float8` (`double precision`).
pub const OID_FLOAT8: u32 = 701;

/// `date`.
pub const OID_DATE: u32 = 1082;

/// `time` (`time without time zone`).
pub const OID_TIME: u32 = 1083;

/// `timetz` (`time with time zone`).
pub const OID_TIMETZ: u32 = 1266;

/// `timestamp` (`timestamp without time zone`).
pub const OID_TIMESTAMP: u32 = 1114;

/// `timestamptz` (`timestamp with time zone`).
pub const OID_TIMESTAMPTZ: u32 = 1184;

/// `interval`.
pub const OID_INTERVAL: u32 = 1186;

/// `numeric` (`decimal`).
pub const OID_NUMERIC: u32 = 1700;

/// `uuid`.
pub const OID_UUID: u32 = 2950;

/// `jsonb`.
pub const OID_JSONB: u32 = 3802;

/// `int4range`.
pub const OID_INT4RANGE: u32 = 3904;

/// `numrange`.
pub const OID_NUMRANGE: u32 = 3906;

/// `tsrange`.
pub const OID_TSRANGE: u32 = 3908;

/// `tstzrange`.
pub const OID_TSTZRANGE: u32 = 3910;

/// `daterange`.
pub const OID_DATERANGE: u32 = 3912;

/// `int8range`.
pub const OID_INT8RANGE: u32 = 3926;

/// `int4multirange`.
pub const OID_INT4MULTIRANGE: u32 = 4451;

/// `nummultirange`.
pub const OID_NUMMULTIRANGE: u32 = 4532;

/// `tsmultirange`.
pub const OID_TSMULTIRANGE: u32 = 4533;

/// `tstzmultirange`.
pub const OID_TSTZMULTIRANGE: u32 = 4534;

/// `datemultirange`.
pub const OID_DATEMULTIRANGE: u32 = 4535;

/// `int8multirange`.
pub const OID_INT8MULTIRANGE: u32 = 4536;

/// `cidr`.
pub const OID_CIDR: u32 = 650;

/// `inet`.
pub const OID_INET: u32 = 869;

/// `macaddr`.
pub const OID_MACADDR: u32 = 829;

/// `macaddr8`.
pub const OID_MACADDR8: u32 = 774;

/// `point`.
pub const OID_POINT: u32 = 600;

/// `lseg`.
pub const OID_LSEG: u32 = 601;

/// `path`.
pub const OID_PATH: u32 = 602;

/// `box`.
pub const OID_BOX: u32 = 603;

/// `polygon`.
pub const OID_POLYGON: u32 = 604;

/// `line`.
pub const OID_LINE: u32 = 628;

/// `circle`.
pub const OID_CIRCLE: u32 = 718;

/// `bit`.
pub const OID_BIT: u32 = 1560;

/// `varbit`.
pub const OID_VARBIT: u32 = 1562;

/// `json[]`.
pub const OID_JSON_ARRAY: u32 = 199;

/// `cidr[]`.
pub const OID_CIDR_ARRAY: u32 = 651;

/// `bool[]`.
pub const OID_BOOL_ARRAY: u32 = 1000;

/// `bytea[]`.
pub const OID_BYTEA_ARRAY: u32 = 1001;

/// `char[]`.
pub const OID_CHAR_ARRAY: u32 = 1002;

/// `name[]`.
pub const OID_NAME_ARRAY: u32 = 1003;

/// `int2[]`.
pub const OID_INT2_ARRAY: u32 = 1005;

/// `int4[]`.
pub const OID_INT4_ARRAY: u32 = 1007;

/// `text[]`.
pub const OID_TEXT_ARRAY: u32 = 1009;

/// `int8[]`.
pub const OID_INT8_ARRAY: u32 = 1016;

/// `float4[]`.
pub const OID_FLOAT4_ARRAY: u32 = 1021;

/// `float8[]`.
pub const OID_FLOAT8_ARRAY: u32 = 1022;

/// `oid[]`.
pub const OID_OID_ARRAY: u32 = 1028;

/// `macaddr[]`.
pub const OID_MACADDR_ARRAY: u32 = 1040;

/// `inet[]`.
pub const OID_INET_ARRAY: u32 = 1041;

/// `timestamp[]`.
pub const OID_TIMESTAMP_ARRAY: u32 = 1115;

/// `date[]`.
pub const OID_DATE_ARRAY: u32 = 1182;

/// `time[]`.
pub const OID_TIME_ARRAY: u32 = 1183;

/// `timetz[]`.
pub const OID_TIMETZ_ARRAY: u32 = 1270;

/// `timestamptz[]`.
pub const OID_TIMESTAMPTZ_ARRAY: u32 = 1185;

/// `interval[]`.
pub const OID_INTERVAL_ARRAY: u32 = 1187;

/// `numeric[]`.
pub const OID_NUMERIC_ARRAY: u32 = 1231;

/// `uuid[]`.
pub const OID_UUID_ARRAY: u32 = 2951;

/// `jsonb[]`.
pub const OID_JSONB_ARRAY: u32 = 3807;

/// `int4range[]`.
pub const OID_INT4RANGE_ARRAY: u32 = 3905;

/// `numrange[]`.
pub const OID_NUMRANGE_ARRAY: u32 = 3907;

/// `tsrange[]`.
pub const OID_TSRANGE_ARRAY: u32 = 3909;

/// `daterange[]`.
pub const OID_DATERANGE_ARRAY: u32 = 3913;

/// `int8range[]`.
pub const OID_INT8RANGE_ARRAY: u32 = 3927;
