// SPDX-License-Identifier: MIT
package naxriscv

import spinal.core._
import spinal.lib._

// Page-indexed predictor trained on physical demand line addresses.
class L2ReadPrefetch extends Component {
  val io = new Bundle {
    val demand = slave(Flow(UInt(32 bits)))
    val prediction = master(Flow(UInt(32 bits)))
  }

  val training = io.demand.stage()
  val page = training.payload(31 downto 12)
  val index = page(2 downto 0)
  val line = training.payload(11 downto 6)
  val valid = Reg(Bits(8 bits)) init(0)
  val pages = Vec.fill(8)(Reg(UInt(17 bits)))
  val lines = Vec.fill(8)(Reg(UInt(6 bits)))
  val matchPage = valid(index) && pages(index) === page(19 downto 3)
  val delta = line.resize(7).asSInt - lines(index).resize(7).asSInt
  val stride = Mux(matchPage && delta >= -16 && delta <= 16, delta, S(1, 7 bits))
  val next = line.resize(8).asSInt + stride.resize(8)
  val eligible = training.valid && page >= 0x20000

  when(eligible) {
    valid(index) := True
    pages(index) := page(19 downto 3)
    lines(index) := line
  }

  val candidate = Flow(UInt(32 bits))
  candidate.valid := eligible && stride =/= 0 && next >= 0 && next < 64
  candidate.payload := page @@ next.asUInt.resize(6) @@ U(0, 6 bits)
  io.prediction << candidate.stage()
}
