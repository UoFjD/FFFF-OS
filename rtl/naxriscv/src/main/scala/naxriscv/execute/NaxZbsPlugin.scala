// SPDX-FileCopyrightText: 2023 "Everybody"
// SPDX-License-Identifier: MIT
// Adapted from Vexii Bitmanip.scala (4e38f271): shared one-hot bit mask,
// with Nax native execution/formatting ownership and unchanged RF latency.
package naxriscv.execute

import naxriscv.Global.XLEN
import naxriscv.DecodeList
import naxriscv.interfaces._
import naxriscv.riscv.IntRegFile._
import spinal.core._
import spinal.lib._
import spinal.lib.pipeline.Stageable

object NaxZbsPlugin extends AreaObject {
  val MODE = Stageable(Bits(2 bits))
}

class NaxZbsPlugin(val euId: String) extends ExecutionUnitElementSimple(euId, true) {
  import NaxZbsPlugin._
  override def euWritebackAt = 0
  override val setup = create early new Setup {
    import SrcKeys._
    require(XLEN.get == 64)
    for ((pattern, mode, immediate) <- Seq(
      (M"0100100----------001-----0110011", 0, false),
      (M"0100100----------101-----0110011", 1, false),
      (M"0110100----------001-----0110011", 2, false),
      (M"0010100----------001-----0110011", 3, false),
      (M"010010-----------001-----0010011", 0, true),
      (M"010010-----------101-----0010011", 1, true),
      (M"011010-----------001-----0010011", 2, true),
      (M"001010-----------001-----0010011", 3, true))) {
      val op = if(immediate) TypeI(pattern) else TypeR(pattern)
      add(op, List(SRC1.RF, if(immediate) SRC2.I else SRC2.RF),
        DecodeList(MODE -> B(mode,2 bits)))
    }
  }

  override val logic = create late new Logic {
    val execute = new ExecuteArea(0) {
      import stage._
      val rs1 = SrcStageables.SRC1.asBits
      val index = SrcStageables.SRC2(5 downto 0).asUInt
      val mask = B(0,64 bits)
      mask(index) := True
      wb.payload := MODE.mux(
        0 -> (rs1 & ~mask),
        1 -> ((rs1 & mask).orR.asBits.resize(64)),
        2 -> (rs1 ^ mask),
        3 -> (rs1 | mask))
    }
  }
}
