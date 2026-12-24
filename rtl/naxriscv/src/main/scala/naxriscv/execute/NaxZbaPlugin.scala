// SPDX-FileCopyrightText: 2023 "Everybody"
// SPDX-License-Identifier: MIT
// Fixed shift/add selection adapted from pinned Vexii ZbaPlugin (4e38f271).
// Nax native execution ownership/formatting is retained.
package naxriscv.execute

import naxriscv.Global.XLEN
import naxriscv.DecodeList
import naxriscv.interfaces._
import naxriscv.riscv.IntRegFile._
import spinal.core._
import spinal.lib._
import spinal.lib.pipeline.Stageable

object NaxZbaPlugin extends AreaObject {
  val MUX = Stageable(Bits(4 bits))
  val UPPER_MUX = Stageable(Bits(4 bits))
  val IMMEDIATE_SHIFT = Stageable(Bool())
}

class NaxZbaPlugin(val euId: String) extends ExecutionUnitElementSimple(euId, true) {
  import NaxZbaPlugin._
  override def euWritebackAt = 0
  override val setup = create early new Setup {
    import SrcKeys._
    require(XLEN.get == 64)
    for ((pattern, select, unsignedWord) <- Seq(
      (M"0010000----------010-----0110011", 2, false),
      (M"0010000----------100-----0110011", 4, false),
      (M"0010000----------110-----0110011", 8, false),
      (M"0010000----------010-----0111011", 2, true),
      (M"0010000----------100-----0111011", 4, true),
      (M"0010000----------110-----0111011", 8, true),
      (M"0000100----------000-----0111011", 1, true))) {
      add(TypeR(pattern), List(SRC1.RF, SRC2.RF),
        DecodeList(MUX -> B(select,4 bits), UPPER_MUX -> B(if(unsignedWord) 0 else select, 4 bits), IMMEDIATE_SHIFT -> False))
    }
    add(TypeI(M"000010-----------001-----0011011"), List(SRC1.RF, SRC2.I),
      DecodeList(MUX -> B(0,4 bits), UPPER_MUX -> B(0,4 bits), IMMEDIATE_SHIFT -> True))
    // .uw is unsigned input conversion, never a sign-extended W result.
  }
  override val logic = create late new Logic {
    val execute = new ExecuteArea(0) {
      import stage._
      // Decode upper-word enables before execute. Shift the masked lanes
      // together so bits 29..31 still cross the word boundary for SHxADD.UW.
      val rs1 = SrcStageables.SRC1.asBits
      val shifted = (0 until 4).map { i =>
        val source = rs1(63 downto 32).andMask(UPPER_MUX(i)) ## rs1(31 downto 0).andMask(MUX(i))
        source.asUInt |<< i
      }.reduce(_ | _)
      val added = shifted + SrcStageables.SRC2.asUInt
      val immediate = rs1(31 downto 0).asUInt.resize(64) |<< SrcStageables.SRC2(5 downto 0).asUInt
      wb.payload := Mux(IMMEDIATE_SHIFT, immediate, added).asBits
    }
  }
}
