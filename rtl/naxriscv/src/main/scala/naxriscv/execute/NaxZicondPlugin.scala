// SPDX-License-Identifier: MIT
// Ratified Zicond1.0 using Nax native source/completion/writeback ownership.
package naxriscv.execute

import naxriscv.Global.XLEN
import naxriscv.DecodeList
import naxriscv.interfaces._
import naxriscv.riscv.IntRegFile._
import spinal.core._
import spinal.lib.pipeline.Stageable

object NaxZicondPlugin extends AreaObject {
  val NONZERO = Stageable(Bool())
}

class NaxZicondPlugin(val euId: String) extends ExecutionUnitElementSimple(euId, true) {
  import NaxZicondPlugin._
  override def euWritebackAt = 0
  override val setup = create early new Setup {
    import SrcKeys._
    require(XLEN.get == 64)
    for((pattern, nonzero) <- Seq(
      (M"0000111----------101-----0110011", false),
      (M"0000111----------111-----0110011", true))) {
      add(TypeR(pattern), List(SRC1.RF,SRC2.RF),
        DecodeList(NONZERO -> Bool(nonzero)))
    }
  }
  override val logic = create late new Logic {
    val execute = new ExecuteArea(0) {
      import stage._
      val conditionNonzero = SrcStageables.SRC2.asBits.orR
      wb.payload := Mux(conditionNonzero === NONZERO,
        B(0,64 bits),SrcStageables.SRC1.asBits)
    }
  }
}
