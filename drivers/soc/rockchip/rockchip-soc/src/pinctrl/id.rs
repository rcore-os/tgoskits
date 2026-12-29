use core::fmt::{Debug, Display};

/// 全局引脚标识 (0-159)
///
/// RK3588 有 5 个 GPIO bank，每个 bank 32 个引脚，共 160 个引脚。
/// 引脚编号规则：pin_id = bank_id * 32 + pin_in_bank
///
/// # 示例
///
/// ```
/// use rockchip_soc::PinId;
///
/// // GPIO0_A0 = PinId 0
/// let pin0 = PinId::new(0).unwrap();
///
/// // GPIO1_A0 = PinId 32
/// let pin32 = PinId::new(32).unwrap();
///
/// // 从 bank 和 pin 创建
/// use rockchip_soc::BankId;
/// let pin = PinId::from_bank_pin(BankId::new(1).unwrap(), 0).unwrap();
/// assert_eq!(pin.raw(), 32);
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PinId(u32);

impl Debug for PinId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        Display::fmt(self, f)?;
        write!(f, "({})", self.raw())
    }
}

impl Display for PinId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let pin = self.pin_in_bank();
        let group = match pin / 8 {
            0 => 'A',
            1 => 'B',
            2 => 'C',
            3 => 'D',
            _ => '?',
        };
        write!(f, "GPIO{}-{group}{}", self.bank().raw(), pin % 8)
    }
}

impl PinId {
    /// 创建新的 PinId
    ///
    /// # 参数
    ///
    /// * `id` - 引脚编号 (0-159)
    ///
    /// # 返回
    ///
    /// 如果 id < 160，返回 `Some(PinId)`，否则返回 `None`
    pub const fn new(id: u32) -> Option<Self> {
        if id < 160 { Some(Self(id)) } else { None }
    }

    /// 获取原始引脚编号
    pub const fn raw(self) -> u32 {
        self.0
    }

    /// 获取引脚所属的 bank (0-4)
    pub const fn bank(self) -> BankId {
        BankId(self.0 / 32)
    }

    /// 获取在 bank 内的引脚编号 (0-31)
    pub const fn pin_in_bank(self) -> u32 {
        self.0 % 32
    }

    /// 从 bank 和 pin_in_bank 创建 PinId
    ///
    /// # 参数
    ///
    /// * `bank` - GPIO bank 标识 (0-4)
    /// * `pin` - bank 内的引脚编号 (0-31)
    pub const fn from_bank_pin(bank: BankId, pin: u32) -> Option<Self> {
        if pin < 32 {
            Some(Self(bank.0 * 32 + pin))
        } else {
            None
        }
    }
}

/// GPIO bank 标识 (0-4)
///
/// RK3588 有 5 个 GPIO bank，每个 bank 包含 32 个引脚。
///
/// # 示例
///
/// ```
/// use rockchip_soc::BankId;
///
/// let bank0 = BankId::new(0).unwrap();
/// assert_eq!(bank0.raw(), 0);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BankId(u32);

impl BankId {
    /// 创建新的 BankId
    ///
    /// # 参数
    ///
    /// * `id` - bank 编号 (0-4)
    ///
    /// # 返回
    ///
    /// 如果 id < 5，返回 `Some(BankId)`，否则返回 `None`
    pub const fn new(id: u32) -> Option<Self> {
        if id < 5 { Some(Self(id)) } else { None }
    }

    /// 获取原始 bank 编号
    pub const fn raw(self) -> u32 {
        self.0
    }
}

impl From<u32> for BankId {
    fn from(id: u32) -> Self {
        Self(id)
    }
}

/// Predefined `PinId` for GPIO0_A0 (bank 0, group A, line 0).
pub const GPIO0_A0: PinId = PinId(0);
/// Predefined `PinId` for GPIO0_A1 (bank 0, group A, line 1).
pub const GPIO0_A1: PinId = PinId(1);
/// Predefined `PinId` for GPIO0_A2 (bank 0, group A, line 2).
pub const GPIO0_A2: PinId = PinId(2);
/// Predefined `PinId` for GPIO0_A3 (bank 0, group A, line 3).
pub const GPIO0_A3: PinId = PinId(3);
/// Predefined `PinId` for GPIO0_A4 (bank 0, group A, line 4).
pub const GPIO0_A4: PinId = PinId(4);
/// Predefined `PinId` for GPIO0_A5 (bank 0, group A, line 5).
pub const GPIO0_A5: PinId = PinId(5);
/// Predefined `PinId` for GPIO0_A6 (bank 0, group A, line 6).
pub const GPIO0_A6: PinId = PinId(6);
/// Predefined `PinId` for GPIO0_A7 (bank 0, group A, line 7).
pub const GPIO0_A7: PinId = PinId(7);
/// Predefined `PinId` for GPIO0_B0 (bank 0, group B, line 0).
pub const GPIO0_B0: PinId = PinId(8);
/// Predefined `PinId` for GPIO0_B1 (bank 0, group B, line 1).
pub const GPIO0_B1: PinId = PinId(9);
/// Predefined `PinId` for GPIO0_B2 (bank 0, group B, line 2).
pub const GPIO0_B2: PinId = PinId(10);
/// Predefined `PinId` for GPIO0_B3 (bank 0, group B, line 3).
pub const GPIO0_B3: PinId = PinId(11);
/// Predefined `PinId` for GPIO0_B4 (bank 0, group B, line 4).
pub const GPIO0_B4: PinId = PinId(12);
/// Predefined `PinId` for GPIO0_B5 (bank 0, group B, line 5).
pub const GPIO0_B5: PinId = PinId(13);
/// Predefined `PinId` for GPIO0_B6 (bank 0, group B, line 6).
pub const GPIO0_B6: PinId = PinId(14);
/// Predefined `PinId` for GPIO0_B7 (bank 0, group B, line 7).
pub const GPIO0_B7: PinId = PinId(15);
/// Predefined `PinId` for GPIO0_C0 (bank 0, group C, line 0).
pub const GPIO0_C0: PinId = PinId(16);
/// Predefined `PinId` for GPIO0_C1 (bank 0, group C, line 1).
pub const GPIO0_C1: PinId = PinId(17);
/// Predefined `PinId` for GPIO0_C2 (bank 0, group C, line 2).
pub const GPIO0_C2: PinId = PinId(18);
/// Predefined `PinId` for GPIO0_C3 (bank 0, group C, line 3).
pub const GPIO0_C3: PinId = PinId(19);
/// Predefined `PinId` for GPIO0_C4 (bank 0, group C, line 4).
pub const GPIO0_C4: PinId = PinId(20);
/// Predefined `PinId` for GPIO0_C5 (bank 0, group C, line 5).
pub const GPIO0_C5: PinId = PinId(21);
/// Predefined `PinId` for GPIO0_C6 (bank 0, group C, line 6).
pub const GPIO0_C6: PinId = PinId(22);
/// Predefined `PinId` for GPIO0_C7 (bank 0, group C, line 7).
pub const GPIO0_C7: PinId = PinId(23);
/// Predefined `PinId` for GPIO0_D0 (bank 0, group D, line 0).
pub const GPIO0_D0: PinId = PinId(24);
/// Predefined `PinId` for GPIO0_D1 (bank 0, group D, line 1).
pub const GPIO0_D1: PinId = PinId(25);
/// Predefined `PinId` for GPIO0_D2 (bank 0, group D, line 2).
pub const GPIO0_D2: PinId = PinId(26);
/// Predefined `PinId` for GPIO0_D3 (bank 0, group D, line 3).
pub const GPIO0_D3: PinId = PinId(27);
/// Predefined `PinId` for GPIO0_D4 (bank 0, group D, line 4).
pub const GPIO0_D4: PinId = PinId(28);
/// Predefined `PinId` for GPIO0_D5 (bank 0, group D, line 5).
pub const GPIO0_D5: PinId = PinId(29);
/// Predefined `PinId` for GPIO0_D6 (bank 0, group D, line 6).
pub const GPIO0_D6: PinId = PinId(30);
/// Predefined `PinId` for GPIO0_D7 (bank 0, group D, line 7).
pub const GPIO0_D7: PinId = PinId(31);

/// Predefined `PinId` for GPIO1_A0 (bank 1, group A, line 0).
pub const GPIO1_A0: PinId = PinId(32);
/// Predefined `PinId` for GPIO1_A1 (bank 1, group A, line 1).
pub const GPIO1_A1: PinId = PinId(33);
/// Predefined `PinId` for GPIO1_A2 (bank 1, group A, line 2).
pub const GPIO1_A2: PinId = PinId(34);
/// Predefined `PinId` for GPIO1_A3 (bank 1, group A, line 3).
pub const GPIO1_A3: PinId = PinId(35);
/// Predefined `PinId` for GPIO1_A4 (bank 1, group A, line 4).
pub const GPIO1_A4: PinId = PinId(36);
/// Predefined `PinId` for GPIO1_A5 (bank 1, group A, line 5).
pub const GPIO1_A5: PinId = PinId(37);
/// Predefined `PinId` for GPIO1_A6 (bank 1, group A, line 6).
pub const GPIO1_A6: PinId = PinId(38);
/// Predefined `PinId` for GPIO1_A7 (bank 1, group A, line 7).
pub const GPIO1_A7: PinId = PinId(39);
/// Predefined `PinId` for GPIO1_B0 (bank 1, group B, line 0).
pub const GPIO1_B0: PinId = PinId(40);
/// Predefined `PinId` for GPIO1_B1 (bank 1, group B, line 1).
pub const GPIO1_B1: PinId = PinId(41);
/// Predefined `PinId` for GPIO1_B2 (bank 1, group B, line 2).
pub const GPIO1_B2: PinId = PinId(42);
/// Predefined `PinId` for GPIO1_B3 (bank 1, group B, line 3).
pub const GPIO1_B3: PinId = PinId(43);
/// Predefined `PinId` for GPIO1_B4 (bank 1, group B, line 4).
pub const GPIO1_B4: PinId = PinId(44);
/// Predefined `PinId` for GPIO1_B5 (bank 1, group B, line 5).
pub const GPIO1_B5: PinId = PinId(45);
/// Predefined `PinId` for GPIO1_B6 (bank 1, group B, line 6).
pub const GPIO1_B6: PinId = PinId(46);
/// Predefined `PinId` for GPIO1_B7 (bank 1, group B, line 7).
pub const GPIO1_B7: PinId = PinId(47);
/// Predefined `PinId` for GPIO1_C0 (bank 1, group C, line 0).
pub const GPIO1_C0: PinId = PinId(48);
/// Predefined `PinId` for GPIO1_C1 (bank 1, group C, line 1).
pub const GPIO1_C1: PinId = PinId(49);
/// Predefined `PinId` for GPIO1_C2 (bank 1, group C, line 2).
pub const GPIO1_C2: PinId = PinId(50);
/// Predefined `PinId` for GPIO1_C3 (bank 1, group C, line 3).
pub const GPIO1_C3: PinId = PinId(51);
/// Predefined `PinId` for GPIO1_C4 (bank 1, group C, line 4).
pub const GPIO1_C4: PinId = PinId(52);
/// Predefined `PinId` for GPIO1_C5 (bank 1, group C, line 5).
pub const GPIO1_C5: PinId = PinId(53);
/// Predefined `PinId` for GPIO1_C6 (bank 1, group C, line 6).
pub const GPIO1_C6: PinId = PinId(54);
/// Predefined `PinId` for GPIO1_C7 (bank 1, group C, line 7).
pub const GPIO1_C7: PinId = PinId(55);
/// Predefined `PinId` for GPIO1_D0 (bank 1, group D, line 0).
pub const GPIO1_D0: PinId = PinId(56);
/// Predefined `PinId` for GPIO1_D1 (bank 1, group D, line 1).
pub const GPIO1_D1: PinId = PinId(57);
/// Predefined `PinId` for GPIO1_D2 (bank 1, group D, line 2).
pub const GPIO1_D2: PinId = PinId(58);
/// Predefined `PinId` for GPIO1_D3 (bank 1, group D, line 3).
pub const GPIO1_D3: PinId = PinId(59);
/// Predefined `PinId` for GPIO1_D4 (bank 1, group D, line 4).
pub const GPIO1_D4: PinId = PinId(60);
/// Predefined `PinId` for GPIO1_D5 (bank 1, group D, line 5).
pub const GPIO1_D5: PinId = PinId(61);
/// Predefined `PinId` for GPIO1_D6 (bank 1, group D, line 6).
pub const GPIO1_D6: PinId = PinId(62);
/// Predefined `PinId` for GPIO1_D7 (bank 1, group D, line 7).
pub const GPIO1_D7: PinId = PinId(63);

/// Predefined `PinId` for GPIO2_A0 (bank 2, group A, line 0).
pub const GPIO2_A0: PinId = PinId(64);
/// Predefined `PinId` for GPIO2_A1 (bank 2, group A, line 1).
pub const GPIO2_A1: PinId = PinId(65);
/// Predefined `PinId` for GPIO2_A2 (bank 2, group A, line 2).
pub const GPIO2_A2: PinId = PinId(66);
/// Predefined `PinId` for GPIO2_A3 (bank 2, group A, line 3).
pub const GPIO2_A3: PinId = PinId(67);
/// Predefined `PinId` for GPIO2_A4 (bank 2, group A, line 4).
pub const GPIO2_A4: PinId = PinId(68);
/// Predefined `PinId` for GPIO2_A5 (bank 2, group A, line 5).
pub const GPIO2_A5: PinId = PinId(69);
/// Predefined `PinId` for GPIO2_A6 (bank 2, group A, line 6).
pub const GPIO2_A6: PinId = PinId(70);
/// Predefined `PinId` for GPIO2_A7 (bank 2, group A, line 7).
pub const GPIO2_A7: PinId = PinId(71);
/// Predefined `PinId` for GPIO2_B0 (bank 2, group B, line 0).
pub const GPIO2_B0: PinId = PinId(72);
/// Predefined `PinId` for GPIO2_B1 (bank 2, group B, line 1).
pub const GPIO2_B1: PinId = PinId(73);
/// Predefined `PinId` for GPIO2_B2 (bank 2, group B, line 2).
pub const GPIO2_B2: PinId = PinId(74);
/// Predefined `PinId` for GPIO2_B3 (bank 2, group B, line 3).
pub const GPIO2_B3: PinId = PinId(75);
/// Predefined `PinId` for GPIO2_B4 (bank 2, group B, line 4).
pub const GPIO2_B4: PinId = PinId(76);
/// Predefined `PinId` for GPIO2_B5 (bank 2, group B, line 5).
pub const GPIO2_B5: PinId = PinId(77);
/// Predefined `PinId` for GPIO2_B6 (bank 2, group B, line 6).
pub const GPIO2_B6: PinId = PinId(78);
/// Predefined `PinId` for GPIO2_B7 (bank 2, group B, line 7).
pub const GPIO2_B7: PinId = PinId(79);
/// Predefined `PinId` for GPIO2_C0 (bank 2, group C, line 0).
pub const GPIO2_C0: PinId = PinId(80);
/// Predefined `PinId` for GPIO2_C1 (bank 2, group C, line 1).
pub const GPIO2_C1: PinId = PinId(81);
/// Predefined `PinId` for GPIO2_C2 (bank 2, group C, line 2).
pub const GPIO2_C2: PinId = PinId(82);
/// Predefined `PinId` for GPIO2_C3 (bank 2, group C, line 3).
pub const GPIO2_C3: PinId = PinId(83);
/// Predefined `PinId` for GPIO2_C4 (bank 2, group C, line 4).
pub const GPIO2_C4: PinId = PinId(84);
/// Predefined `PinId` for GPIO2_C5 (bank 2, group C, line 5).
pub const GPIO2_C5: PinId = PinId(85);
/// Predefined `PinId` for GPIO2_C6 (bank 2, group C, line 6).
pub const GPIO2_C6: PinId = PinId(86);
/// Predefined `PinId` for GPIO2_C7 (bank 2, group C, line 7).
pub const GPIO2_C7: PinId = PinId(87);
/// Predefined `PinId` for GPIO2_D0 (bank 2, group D, line 0).
pub const GPIO2_D0: PinId = PinId(88);
/// Predefined `PinId` for GPIO2_D1 (bank 2, group D, line 1).
pub const GPIO2_D1: PinId = PinId(89);
/// Predefined `PinId` for GPIO2_D2 (bank 2, group D, line 2).
pub const GPIO2_D2: PinId = PinId(90);
/// Predefined `PinId` for GPIO2_D3 (bank 2, group D, line 3).
pub const GPIO2_D3: PinId = PinId(91);
/// Predefined `PinId` for GPIO2_D4 (bank 2, group D, line 4).
pub const GPIO2_D4: PinId = PinId(92);
/// Predefined `PinId` for GPIO2_D5 (bank 2, group D, line 5).
pub const GPIO2_D5: PinId = PinId(93);
/// Predefined `PinId` for GPIO2_D6 (bank 2, group D, line 6).
pub const GPIO2_D6: PinId = PinId(94);
/// Predefined `PinId` for GPIO2_D7 (bank 2, group D, line 7).
pub const GPIO2_D7: PinId = PinId(95);

/// Predefined `PinId` for GPIO3_A0 (bank 3, group A, line 0).
pub const GPIO3_A0: PinId = PinId(96);
/// Predefined `PinId` for GPIO3_A1 (bank 3, group A, line 1).
pub const GPIO3_A1: PinId = PinId(97);
/// Predefined `PinId` for GPIO3_A2 (bank 3, group A, line 2).
pub const GPIO3_A2: PinId = PinId(98);
/// Predefined `PinId` for GPIO3_A3 (bank 3, group A, line 3).
pub const GPIO3_A3: PinId = PinId(99);
/// Predefined `PinId` for GPIO3_A4 (bank 3, group A, line 4).
pub const GPIO3_A4: PinId = PinId(100);
/// Predefined `PinId` for GPIO3_A5 (bank 3, group A, line 5).
pub const GPIO3_A5: PinId = PinId(101);
/// Predefined `PinId` for GPIO3_A6 (bank 3, group A, line 6).
pub const GPIO3_A6: PinId = PinId(102);
/// Predefined `PinId` for GPIO3_A7 (bank 3, group A, line 7).
pub const GPIO3_A7: PinId = PinId(103);
/// Predefined `PinId` for GPIO3_B0 (bank 3, group B, line 0).
pub const GPIO3_B0: PinId = PinId(104);
/// Predefined `PinId` for GPIO3_B1 (bank 3, group B, line 1).
pub const GPIO3_B1: PinId = PinId(105);
/// Predefined `PinId` for GPIO3_B2 (bank 3, group B, line 2).
pub const GPIO3_B2: PinId = PinId(106);
/// Predefined `PinId` for GPIO3_B3 (bank 3, group B, line 3).
pub const GPIO3_B3: PinId = PinId(107);
/// Predefined `PinId` for GPIO3_B4 (bank 3, group B, line 4).
pub const GPIO3_B4: PinId = PinId(108);
/// Predefined `PinId` for GPIO3_B5 (bank 3, group B, line 5).
pub const GPIO3_B5: PinId = PinId(109);
/// Predefined `PinId` for GPIO3_B6 (bank 3, group B, line 6).
pub const GPIO3_B6: PinId = PinId(110);
/// Predefined `PinId` for GPIO3_B7 (bank 3, group B, line 7).
pub const GPIO3_B7: PinId = PinId(111);
/// Predefined `PinId` for GPIO3_C0 (bank 3, group C, line 0).
pub const GPIO3_C0: PinId = PinId(112);
/// Predefined `PinId` for GPIO3_C1 (bank 3, group C, line 1).
pub const GPIO3_C1: PinId = PinId(113);
/// Predefined `PinId` for GPIO3_C2 (bank 3, group C, line 2).
pub const GPIO3_C2: PinId = PinId(114);
/// Predefined `PinId` for GPIO3_C3 (bank 3, group C, line 3).
pub const GPIO3_C3: PinId = PinId(115);
/// Predefined `PinId` for GPIO3_C4 (bank 3, group C, line 4).
pub const GPIO3_C4: PinId = PinId(116);
/// Predefined `PinId` for GPIO3_C5 (bank 3, group C, line 5).
pub const GPIO3_C5: PinId = PinId(117);
/// Predefined `PinId` for GPIO3_C6 (bank 3, group C, line 6).
pub const GPIO3_C6: PinId = PinId(118);
/// Predefined `PinId` for GPIO3_C7 (bank 3, group C, line 7).
pub const GPIO3_C7: PinId = PinId(119);
/// Predefined `PinId` for GPIO3_D0 (bank 3, group D, line 0).
pub const GPIO3_D0: PinId = PinId(120);
/// Predefined `PinId` for GPIO3_D1 (bank 3, group D, line 1).
pub const GPIO3_D1: PinId = PinId(121);
/// Predefined `PinId` for GPIO3_D2 (bank 3, group D, line 2).
pub const GPIO3_D2: PinId = PinId(122);
/// Predefined `PinId` for GPIO3_D3 (bank 3, group D, line 3).
pub const GPIO3_D3: PinId = PinId(123);
/// Predefined `PinId` for GPIO3_D4 (bank 3, group D, line 4).
pub const GPIO3_D4: PinId = PinId(124);
/// Predefined `PinId` for GPIO3_D5 (bank 3, group D, line 5).
pub const GPIO3_D5: PinId = PinId(125);
/// Predefined `PinId` for GPIO3_D6 (bank 3, group D, line 6).
pub const GPIO3_D6: PinId = PinId(126);
/// Predefined `PinId` for GPIO3_D7 (bank 3, group D, line 7).
pub const GPIO3_D7: PinId = PinId(127);

/// Predefined `PinId` for GPIO4_A0 (bank 4, group A, line 0).
pub const GPIO4_A0: PinId = PinId(128);
/// Predefined `PinId` for GPIO4_A1 (bank 4, group A, line 1).
pub const GPIO4_A1: PinId = PinId(129);
/// Predefined `PinId` for GPIO4_A2 (bank 4, group A, line 2).
pub const GPIO4_A2: PinId = PinId(130);
/// Predefined `PinId` for GPIO4_A3 (bank 4, group A, line 3).
pub const GPIO4_A3: PinId = PinId(131);
/// Predefined `PinId` for GPIO4_A4 (bank 4, group A, line 4).
pub const GPIO4_A4: PinId = PinId(132);
/// Predefined `PinId` for GPIO4_A5 (bank 4, group A, line 5).
pub const GPIO4_A5: PinId = PinId(133);
/// Predefined `PinId` for GPIO4_A6 (bank 4, group A, line 6).
pub const GPIO4_A6: PinId = PinId(134);
/// Predefined `PinId` for GPIO4_A7 (bank 4, group A, line 7).
pub const GPIO4_A7: PinId = PinId(135);
/// Predefined `PinId` for GPIO4_B0 (bank 4, group B, line 0).
pub const GPIO4_B0: PinId = PinId(136);
/// Predefined `PinId` for GPIO4_B1 (bank 4, group B, line 1).
pub const GPIO4_B1: PinId = PinId(137);
/// Predefined `PinId` for GPIO4_B2 (bank 4, group B, line 2).
pub const GPIO4_B2: PinId = PinId(138);
/// Predefined `PinId` for GPIO4_B3 (bank 4, group B, line 3).
pub const GPIO4_B3: PinId = PinId(139);
/// Predefined `PinId` for GPIO4_B4 (bank 4, group B, line 4).
pub const GPIO4_B4: PinId = PinId(140);
/// Predefined `PinId` for GPIO4_B5 (bank 4, group B, line 5).
pub const GPIO4_B5: PinId = PinId(141);
/// Predefined `PinId` for GPIO4_B6 (bank 4, group B, line 6).
pub const GPIO4_B6: PinId = PinId(142);
/// Predefined `PinId` for GPIO4_B7 (bank 4, group B, line 7).
pub const GPIO4_B7: PinId = PinId(143);
/// Predefined `PinId` for GPIO4_C0 (bank 4, group C, line 0).
pub const GPIO4_C0: PinId = PinId(144);
/// Predefined `PinId` for GPIO4_C1 (bank 4, group C, line 1).
pub const GPIO4_C1: PinId = PinId(145);
/// Predefined `PinId` for GPIO4_C2 (bank 4, group C, line 2).
pub const GPIO4_C2: PinId = PinId(146);
/// Predefined `PinId` for GPIO4_C3 (bank 4, group C, line 3).
pub const GPIO4_C3: PinId = PinId(147);
/// Predefined `PinId` for GPIO4_C4 (bank 4, group C, line 4).
pub const GPIO4_C4: PinId = PinId(148);
/// Predefined `PinId` for GPIO4_C5 (bank 4, group C, line 5).
pub const GPIO4_C5: PinId = PinId(149);
/// Predefined `PinId` for GPIO4_C6 (bank 4, group C, line 6).
pub const GPIO4_C6: PinId = PinId(150);
/// Predefined `PinId` for GPIO4_C7 (bank 4, group C, line 7).
pub const GPIO4_C7: PinId = PinId(151);
/// Predefined `PinId` for GPIO4_D0 (bank 4, group D, line 0).
pub const GPIO4_D0: PinId = PinId(152);
/// Predefined `PinId` for GPIO4_D1 (bank 4, group D, line 1).
pub const GPIO4_D1: PinId = PinId(153);
/// Predefined `PinId` for GPIO4_D2 (bank 4, group D, line 2).
pub const GPIO4_D2: PinId = PinId(154);
/// Predefined `PinId` for GPIO4_D3 (bank 4, group D, line 3).
pub const GPIO4_D3: PinId = PinId(155);
/// Predefined `PinId` for GPIO4_D4 (bank 4, group D, line 4).
pub const GPIO4_D4: PinId = PinId(156);
/// Predefined `PinId` for GPIO4_D5 (bank 4, group D, line 5).
pub const GPIO4_D5: PinId = PinId(157);
/// Predefined `PinId` for GPIO4_D6 (bank 4, group D, line 6).
pub const GPIO4_D6: PinId = PinId(158);
/// Predefined `PinId` for GPIO4_D7 (bank 4, group D, line 7).
pub const GPIO4_D7: PinId = PinId(159);
