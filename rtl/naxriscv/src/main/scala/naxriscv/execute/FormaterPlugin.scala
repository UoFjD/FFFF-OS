// SPDX-FileCopyrightText: 2023 "Everybody"
//
// SPDX-License-Identifier: MIT

package naxriscv.execute

import naxriscv.{DecodeList, Global}
import naxriscv.interfaces.{MicroOp, RD}
import naxriscv.riscv.IntRegFile
import naxriscv.utilities._
import spinal.core._
import spinal.lib._
import spinal.lib.pipeline.Stageable

import scala.collection.mutable
import scala.collection.mutable.ArrayBuffer

class IntFormatPlugin(val euId : String) extends Plugin{
  withPrefix(euId)

  case class SignExtend(op : MicroOp, bitId : Int)
  case class Spec(port : Flow[Bits],
                  stageId : Int,
                  writeLatency : Int){
    val signExtends = ArrayBuffer[SignExtend]()
  }
  val portToSpec = mutable.LinkedHashMap[Flow[Bits],Spec]()

  def access(stageId : Int, writeLatency : Int) : Flow[Bits] = {
    val port = Flow(Bits(Global.XLEN bits))
    portToSpec(port) = Spec(port, stageId, writeLatency)
    port
  }

  def signExtend(port : Flow[Bits], microOp: MicroOp, bitId : Int) = {
    portToSpec(port).signExtends += SignExtend(microOp, bitId)
  }

  val setup = create early new Area{
    val eu = findService[ExecutionUnitBase](_.euId == euId)
    eu.retain()
  }

  val logic = create late new Area{
    val s = setup.get
    import s._
    val specs = portToSpec.values
    val grouped = specs.groupByLinked(_.stageId)
    val stages = for(group <- grouped.values) yield new Area{
      val writeLatency = group.map(_.writeLatency).min
      val stageId = group.head.stageId
      val stage = eu.getExecute(stageId)

      val wb = eu.newWriteback(IntRegFile, RD, stage, writeLatency)
      val hits = B(group.map(_.port.valid))
      wb.valid := stage.isValid && hits.orR

      // Apply sign-extension per producer port before the wide writeback MuxOH
      // so unrelated ALU/Zba/Zbs/Zicond ports do not sit behind chained SEXT muxes.
      val formattedPayloads = group.zipWithIndex.map { case (spec, portIdx) =>
        val srcPayload = spec.port.payload
        val formatted = CombInit(srcPayload)
        val signExtendsGroups = spec.signExtends.groupByLinked(_.bitId).map(_._2)
        for(seg <- signExtendsGroups) {
          val bitId = seg.head.bitId
          val DO_IT = Stageable(Bool()).setName(s"INT_FORMAT_SEXT_S${stageId}_P${portIdx}_B${bitId}")
          eu.setDecodingDefault(DO_IT, False)
          for(e <- seg){
            eu.addDecoding(e.op, DecodeList(DO_IT -> True))
          }
          when(stage(DO_IT)){
            formatted(Global.XLEN.get-1 downto bitId+1) := (default -> srcPayload(bitId))
          }
        }
        formatted
      }
      wb.payload := MuxOH.or(hits, formattedPayloads, true)
    }

    eu.release()
  }
}
