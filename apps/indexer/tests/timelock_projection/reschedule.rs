use degov_datalens_indexer::InMemoryTimelockProjectionRepository;

use super::*;

#[test]
fn test_latest_canonical_schedule_can_replace_cancellation_for_the_same_id() {
    for queue_block in [10, 11] {
        let scheduled = TimelockProjectionEvent {
            log: log(queue_block, 0, 7),
            event: DecodedTimelockEvent::CallScheduled(CallScheduledEvent {
                id: operation_id(),
                index: "0".to_owned(),
                target: "0xCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC".to_owned(),
                value: "100".to_owned(),
                data: "0x1234".to_owned(),
                predecessor: predecessor_id(),
                delay: "3600".to_owned(),
            }),
        };
        let cancelled = TimelockProjectionEvent {
            log: log(10, 0, 5),
            event: DecodedTimelockEvent::Cancelled(TimelockOperationIdEvent { id: operation_id() }),
        };
        let batch = project_timelock_events(&context(), vec![scheduled.clone(), cancelled.clone()])
            .unwrap();
        assert_eq!(batch.timelock_operations[0].state, "Queued");
        assert_eq!(batch.timelock_operations[0].log_index, 7);

        let cancellation = project_timelock_events(&context(), vec![cancelled]).unwrap();
        let reschedule = project_timelock_events(&context(), vec![scheduled]).unwrap();
        let mut repository = InMemoryTimelockProjectionRepository::default();
        repository.apply(&cancellation).unwrap();
        assert_eq!(
            repository.timelock_operations()[&operation_ref()].state,
            "Cancelled"
        );
        repository.apply(&reschedule).unwrap();
        repository.apply(&cancellation).unwrap();
        let operation = &repository.timelock_operations()[&operation_ref()];
        assert_eq!(operation.state, "Queued");
        assert_eq!(operation.log_index, 7);
        assert_eq!(operation.queued_block_number, Some(queue_block.to_string()));
        assert_eq!(operation.cancelled_block_number.as_deref(), Some("10"));

        let mut stale_schedule = reschedule;
        stale_schedule.timelock_operations[0].queued_block_number = Some("9".to_owned());
        stale_schedule.timelock_operations[0].ready_at = Some("25".to_owned());
        repository.apply(&stale_schedule).unwrap();
        let operation = &repository.timelock_operations()[&operation_ref()];
        assert_eq!(operation.queued_block_number, Some(queue_block.to_string()));
        assert_ne!(operation.ready_at.as_deref(), Some("25"));
    }
}
